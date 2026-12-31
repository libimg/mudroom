//! Pure-Rust `smb://` (SMB2/3) endpoint backed by `smb`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use libimg_core::ImgResult;
use libimg_io::{ByteSink, ByteSource};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointUri, EntryMeta, MAX_CONCURRENCY, RelPath, Result, SmbConfig,
    SmbLocation, TransferError,
};
use smb::connection::EncryptionMode;
use smb::connection::transformer::TransformPhase;
use smb::resource::file_util::GetLen;
use smb::{
    Client, ClientConfig, ConnectionConfig, CreateDisposition, CreateOptions, DirAccessMask,
    Directory, Error as SmbError, File as SmbFile, FileAccessMask, FileAttributes,
    FileBasicInformation, FileCreateArgs, FileDirectoryInformation, FileRenameInformation,
    Resource, Status, Tree, UncPath,
};

use crate::nas::{
    PositionalReader, StageCommitOps, block_on, check_written, clamp_io_len, cleanup_timeout,
    commit_staged, join_rel, listing_result, read_secret_env, read_want, resolve_user, staging_key,
    timed, transfer_to_img,
};
use crate::{
    CommitOutcome, DestEndpoint, ListingResult, OpenedStream, SourceEndpoint, StagedSink,
    hash_reader, io_err,
};

const DEFAULT_SMB_IO_LEN: usize = 64 * 1024;
const MAX_SMB_IO_LEN: usize = 1024 * 1024;
/// 100-ns ticks between the Windows FILETIME epoch (1601-01-01) and Unix epoch (1970-01-01).
const FILETIME_UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
const STATUS_NO_SUCH_FILE: u32 = 0xC000_000F;
const STATUS_NOT_A_DIRECTORY: u32 = 0xC000_0103;
const SMB_SETUP_SIGN_RACE_ATTEMPTS: usize = 8;

struct SmbInner {
    uri: EndpointUri,
    /// Backslash-separated path relative to share root (`""` for share root).
    root: String,
    single: Option<String>,
    timeout: Duration,
    concurrency: usize,
    max_read_len: usize,
    max_write_len: usize,
    tree: Option<Arc<Tree>>,
    client: Option<Client>,
}

impl Drop for SmbInner {
    fn drop(&mut self) {
        // `smb` async handlers spawn cleanup tasks in `Drop`; move both `tree` and `client`
        // onto the shared NAS Tokio runtime so last-ref drops from sync callers never panic.
        let tree = self.tree.take();
        let client = self.client.take();
        if (tree.is_some() || client.is_some())
            && let Ok(rt) = crate::nas::runtime()
        {
            let t = cleanup_timeout(self.timeout);
            rt.spawn(async move {
                drop(tree);
                if let Some(client) = client {
                    let _ = tokio::time::timeout(t, client.close()).await;
                    drop(client);
                }
            });
        }
    }
}

/// Connected `smb://` (SMB2/3) [`SourceEndpoint`] and [`DestEndpoint`].
#[derive(Clone)]
pub struct SmbEndpoint(Arc<SmbInner>);

impl fmt::Debug for SmbEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmbEndpoint")
            .field("uri", &self.0.uri)
            .field("concurrency", &self.0.concurrency)
            .field("timeout", &self.0.timeout)
            .finish()
    }
}

impl SmbEndpoint {
    /// Connect using process environment variables for `password_env` and fallback `USER`.
    pub fn new(uri: EndpointUri, cfg: SmbConfig) -> Result<Self> {
        Self::with_env(uri, cfg, |k| std::env::var(k).ok())
    }

    /// Connect using an injected environment lookup (avoids mutating process env in callers/tests).
    pub fn with_env(
        uri: EndpointUri,
        cfg: SmbConfig,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        cfg.validate()?;
        let loc = uri.smb_location()?;
        let user = resolve_user("smb", loc.user.as_deref(), cfg.user.as_deref(), &env)?;
        let domain = loc.domain.as_deref().or(cfg.domain.as_deref());
        let pw_var = cfg.password_env.as_deref().ok_or_else(|| {
            TransferError::InvalidConfig(
                "smb:// requires --smb-password-env (or [nas.smb].password_env)".into(),
            )
        })?;
        let password = read_secret_env("SMB password", pw_var, &env)?;
        let principal = match domain {
            Some(d) => format!("{d}\\{user}"),
            None => user,
        };
        let timeout = Duration::from_secs(cfg.timeout_secs);
        let inner = block_on(connect_smb(uri, loc, cfg, principal, password, timeout))??;
        Ok(Self(Arc::new(inner)))
    }

    fn open_source_handle(&self, key: &RelPath) -> Result<(Arc<SmbByteSource>, EntryMeta)> {
        let inner = Arc::clone(&self.0);
        let (file, len, mtime_ns) = block_on(async {
            let path = inner.resolve_jailed(key)?;
            let access = FileAccessMask::new()
                .with_file_read_data(true)
                .with_file_read_attributes(true)
                .with_synchronize(true);
            let opts = CreateOptions::new()
                .with_non_directory_file(true)
                .with_open_reparse_point(true);
            let args = FileCreateArgs::make_open_existing(access).with_options(opts);
            let res = inner
                .op("smb open", inner.tree().create(&path, &args))
                .await?;
            let file = match res {
                Resource::File(f) => f,
                other => {
                    inner.close_resource(other).await;
                    return Err(TransferError::NotFound(format!("not a file: {key}")));
                }
            };
            let info = async {
                let basic: FileBasicInformation = inner.op("smb stat", file.query_info()).await?;
                if basic.file_attributes.reparse_point() {
                    return Err(TransferError::PathTraversal(format!(
                        "reparse point in '{key}'"
                    )));
                }
                let len = inner.op("smb len", file.get_len()).await?;
                Ok((len, filetime_to_unix_ns(*basic.last_write_time)))
            }
            .await;
            match info {
                Ok((len, mt)) => Ok((file, len, mt)),
                Err(e) => {
                    let _ = inner.op("smb close", file.close()).await;
                    Err(e)
                }
            }
        })??;
        let meta = EntryMeta {
            key: key.to_string(),
            size_bytes: Some(len),
            mtime_ns,
            ..Default::default()
        };
        let src = Arc::new(SmbByteSource {
            inner,
            file: Some(file),
            len,
        });
        Ok((src, meta))
    }

    fn stat_key(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        let inner = &self.0;
        block_on(async {
            let path = inner.resolve_jailed(key)?;
            inner.stat_path(&path, key.as_str()).await
        })?
    }
}

fn is_setup_sign_verify_race(e: &SmbError) -> bool {
    // `smb` 0.13's `SessionSetup::_setup_loop` enqueues the final `SESSION_SETUP` frame before
    // `make_channel` installs `session.channel`. If the server's signed `STATUS_SUCCESS` reply
    // arrives first on `ParallelWorker::recv_task`, `verify_plain_incoming` rejects it with
    // `"Message is required to be signed, but no channel is set up!"`, which `transform_incoming`
    // erases (alongside `SignatureVerificationFailed`) into `TransformError { outgoing: false,
    // phase: SignVerify, why: "Failed to verify incoming message!", .. }`. Because `te.why` is
    // uniform across both causes, a genuine bad signature during `share_connect` also retries up to
    // `SMB_SETUP_SIGN_RACE_ATTEMPTS` before failing closed; drop once `smb` > 0.13.0 fixes it.
    matches!(
        e,
        SmbError::TranformFailed(te) if !te.outgoing && matches!(te.phase, TransformPhase::SignVerify)
    )
}

async fn connect_smb(
    uri: EndpointUri,
    loc: SmbLocation,
    cfg: SmbConfig,
    principal: String,
    password: String,
    timeout: Duration,
) -> Result<SmbInner> {
    let client_cfg = ClientConfig {
        // Disable DFS referrals so credentials are never forwarded to another host.
        dfs: false,
        connection: ConnectionConfig {
            port: Some(loc.port),
            timeout: Some(timeout),
            encryption_mode: if cfg.require_encryption {
                EncryptionMode::Required
            } else {
                EncryptionMode::Allowed
            },
            allow_unsigned_guest_access: false,
            compression_enabled: false,
            smb2_only_negotiate: true,
            credits_backlog: Some(256),
            ..Default::default()
        },
        ..Default::default()
    };
    let share_unc = UncPath::new(&loc.host)
        .and_then(|u| u.with_share(&loc.share))
        .map_err(|e| TransferError::InvalidUri(format!("smb UNC path: {e}")))?;
    let client = timed(timeout, "smb connect", async {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let client = Client::new(client_cfg.clone());
            match client
                .share_connect(&share_unc, &principal, password.clone())
                .await
            {
                Ok(()) => return Ok(client),
                Err(e)
                    if attempt < SMB_SETUP_SIGN_RACE_ATTEMPTS && is_setup_sign_verify_race(&e) =>
                {
                    let _ = tokio::time::timeout(cleanup_timeout(timeout), client.close()).await;
                }
                Err(e) => {
                    let close_t = cleanup_timeout(timeout);
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(close_t, client.close()).await;
                    });
                    return Err(smb_err("smb connect", e));
                }
            }
        }
    })
    .await?;
    let tree = timed(timeout, "smb tree", async {
        client
            .get_tree(&share_unc)
            .await
            .map_err(|e| smb_err("smb tree", e))
    })
    .await?;
    let (mut max_read_len, mut max_write_len) = (DEFAULT_SMB_IO_LEN, DEFAULT_SMB_IO_LEN);
    if let Ok(conn) = client.get_connection(&loc.host).await
        && let Some(info) = conn.conn_info()
    {
        max_read_len = clamp_io_len(
            u64::from(info.negotiation.max_read_size),
            DEFAULT_SMB_IO_LEN,
            MAX_SMB_IO_LEN,
        );
        max_write_len = clamp_io_len(
            u64::from(info.negotiation.max_write_size),
            DEFAULT_SMB_IO_LEN,
            MAX_SMB_IO_LEN,
        );
    }

    let root = loc.path.replace('/', "\\");
    let mut inner = SmbInner {
        uri,
        root,
        single: None,
        timeout,
        concurrency: cfg.concurrency.clamp(1, MAX_CONCURRENCY),
        max_read_len,
        max_write_len,
        tree: Some(tree),
        client: Some(client),
    };
    if !inner.root.is_empty() {
        let leaf = loc
            .path
            .rsplit_once('/')
            .map_or(loc.path.as_str(), |(_, n)| n);
        if inner.stat_path(&inner.root, leaf).await?.is_some() {
            inner.single = Some(RelPath::parse(leaf)?.to_string());
        }
    }
    Ok(inner)
}

impl SmbInner {
    fn tree(&self) -> &Tree {
        self.tree
            .as_deref()
            .expect("SmbInner tree active until Drop")
    }

    async fn op<T>(
        &self,
        ctx: &str,
        fut: impl std::future::Future<Output = std::result::Result<T, SmbError>>,
    ) -> Result<T> {
        timed(self.timeout, ctx, async {
            fut.await.map_err(|e| smb_err(ctx, e))
        })
        .await
    }

    async fn close_resource(&self, res: Resource) {
        let t = cleanup_timeout(self.timeout);
        match res {
            Resource::File(f) => drop(tokio::time::timeout(t, f.close()).await),
            Resource::Directory(d) => drop(tokio::time::timeout(t, d.close()).await),
            Resource::Pipe(p) => drop(tokio::time::timeout(t, p.close()).await),
        }
    }

    fn resolve_under(&self, key: &RelPath) -> String {
        join_smb(&self.root, &key.as_str().replace('/', "\\"))
    }

    fn resolve_jailed(&self, key: &RelPath) -> Result<String> {
        if let Some(s) = &self.single {
            return if key.as_str() == s {
                Ok(self.root.clone())
            } else {
                Err(TransferError::NotFound(format!("{} lacks {key}", self.uri)))
            };
        }
        Ok(self.resolve_under(key))
    }

    async fn stat_path(&self, smb_path: &str, key: &str) -> Result<Option<EntryMeta>> {
        let access = FileAccessMask::new()
            .with_file_read_attributes(true)
            .with_synchronize(true);
        let opts = CreateOptions::new().with_open_reparse_point(true);
        let args = FileCreateArgs::make_open_existing(access).with_options(opts);
        let res = match self
            .op("smb stat", self.tree().create(smb_path, &args))
            .await
        {
            Ok(r) => r,
            Err(TransferError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        match res {
            Resource::File(f) => {
                let out = async {
                    let basic: FileBasicInformation = self.op("smb stat", f.query_info()).await?;
                    if basic.file_attributes.reparse_point() {
                        return Err(TransferError::PathTraversal(format!(
                            "reparse point in '{key}'"
                        )));
                    }
                    let len = self.op("smb len", f.get_len()).await?;
                    Ok(Some(EntryMeta {
                        key: key.to_owned(),
                        size_bytes: Some(len),
                        mtime_ns: filetime_to_unix_ns(*basic.last_write_time),
                        ..Default::default()
                    }))
                }
                .await;
                let _ = self.op("smb close", f.close()).await;
                out
            }
            Resource::Directory(d) => {
                let basic: Result<FileBasicInformation> = self.op("smb stat", d.query_info()).await;
                let _ = self.op("smb close", d.close()).await;
                if basic?.file_attributes.reparse_point() {
                    return Err(TransferError::PathTraversal(format!(
                        "reparse point in '{key}'"
                    )));
                }
                Ok(None)
            }
            other => {
                self.close_resource(other).await;
                Ok(None)
            }
        }
    }

    async fn mkdir_all(&self, dir_smb: &str) -> Result<()> {
        if dir_smb.is_empty() {
            return Ok(());
        }
        let access: FileAccessMask = DirAccessMask::new()
            .with_list_directory(true)
            .with_read_attributes(true)
            .with_synchronize(true)
            .into();
        let args = FileCreateArgs::make_open_existing(access)
            .with_disposition(CreateDisposition::OpenIf)
            .with_attributes(FileAttributes::new().with_directory(true))
            .with_options(
                CreateOptions::new()
                    .with_directory_file(true)
                    .with_open_reparse_point(true),
            );
        let mut cur = String::new();
        for seg in dir_smb.split('\\').filter(|s| !s.is_empty()) {
            cur = join_smb(&cur, seg);
            let res = self
                .op("smb mkdir", self.tree().create(&cur, &args))
                .await?;
            match res {
                Resource::Directory(d) => {
                    let basic: Result<FileBasicInformation> =
                        self.op("smb stat", d.query_info()).await;
                    let _ = self.op("smb close", d.close()).await;
                    if basic?.file_attributes.reparse_point() {
                        return Err(TransferError::PathTraversal(format!(
                            "reparse point '{seg}' in '{dir_smb}'"
                        )));
                    }
                }
                other => {
                    self.close_resource(other).await;
                    return Err(TransferError::Io(
                        format!("smb mkdir: '{cur}' is not a directory"),
                        false,
                    ));
                }
            }
        }
        Ok(())
    }

    async fn ensure_parent_of(&self, key: &RelPath) -> Result<()> {
        let parent = key.parent_dir();
        let dir = if parent.is_empty() {
            self.root.clone()
        } else {
            join_smb(&self.root, &parent.replace('/', "\\"))
        };
        self.mkdir_all(&dir).await
    }

    async fn remove_raw(&self, smb_path: &str, label: &str) -> Result<()> {
        let access = FileAccessMask::new()
            .with_delete(true)
            .with_file_read_attributes(true)
            .with_synchronize(true);
        let opts = CreateOptions::new()
            .with_non_directory_file(true)
            .with_open_reparse_point(true);
        let args = FileCreateArgs::make_open_existing(access).with_options(opts);
        let res = self
            .op("smb remove", self.tree().create(smb_path, &args))
            .await?;
        let Resource::File(f) = res else {
            self.close_resource(res).await;
            return Err(TransferError::NotFound(format!("not a file: {label}")));
        };
        let out = async {
            let basic: FileBasicInformation = self.op("smb stat", f.query_info()).await?;
            if basic.file_attributes.reparse_point() {
                return Err(TransferError::PathTraversal(format!(
                    "reparse point in '{label}'"
                )));
            }
            self.op("smb delete", f.mark_for_deletion()).await
        }
        .await;
        let close_res = self.op("smb close", f.close()).await;
        out.and(close_res)
    }
}

impl SourceEndpoint for SmbEndpoint {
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
                let m = inner
                    .stat_path(&inner.root, s)
                    .await?
                    .ok_or_else(|| TransferError::NotFound(inner.uri.to_string()))?;
                return Ok(vec![m]);
            }
            let mut out = Vec::new();
            let mut stack = vec![(inner.root.clone(), String::new())];
            let args = FileCreateArgs::make_list_dir();
            while let Some((dir_path, rel_prefix)) = stack.pop() {
                let res = inner
                    .op("smb opendir", inner.tree().create(&dir_path, &args))
                    .await?;
                let Resource::Directory(dir) = res else {
                    inner.close_resource(res).await;
                    return Err(TransferError::NotFound(format!(
                        "not a directory: {dir_path}"
                    )));
                };
                let dir = Arc::new(dir);
                let read_res: Result<()> = async {
                    let stream = inner
                        .op(
                            "smb readdir",
                            Directory::query::<FileDirectoryInformation>(&dir, "*"),
                        )
                        .await?;
                    let mut stream = std::pin::pin!(stream);
                    loop {
                        let next = timed(inner.timeout, "smb readdir", async {
                            match stream.next().await {
                                None => Ok(None),
                                Some(Ok(item)) => Ok(Some(item)),
                                Some(Err(e))
                                    if matches!(smb_status(&e), Some(STATUS_NO_SUCH_FILE))
                                        || smb_status(&e)
                                            .and_then(|c| Status::try_from(c).ok())
                                            == Some(Status::NoMoreFiles) =>
                                {
                                    Ok(None)
                                }
                                Some(Err(e)) => Err(smb_err("smb readdir", e)),
                            }
                        })
                        .await?;
                        let Some(item) = next else { break };
                        let name = item.file_name.to_string();
                        let Some(rel) = join_rel(&rel_prefix, &name) else {
                            continue;
                        };
                        let attrs = item.file_attributes;
                        if attrs.reparse_point() {
                            continue;
                        }
                        if attrs.directory() {
                            stack.push((join_smb(&dir_path, &name), rel.to_string()));
                        } else {
                            out.push(EntryMeta {
                                key: rel.to_string(),
                                size_bytes: Some(item.end_of_file),
                                mtime_ns: filetime_to_unix_ns(*item.last_write_time),
                                ..Default::default()
                            });
                        }
                    }
                    Ok(())
                }
                .await;
                let _ = inner.op("smb close", dir.close()).await;
                read_res?;
            }
            Ok(out)
        })??;
        Ok(listing_result(entries, if_none_match))
    }
    fn probe(&self) -> Result<()> {
        let inner = &self.0;
        block_on(async {
            if let Some(s) = &inner.single {
                inner
                    .stat_path(&inner.root, s)
                    .await?
                    .ok_or_else(|| TransferError::NotFound(inner.uri.to_string()))?;
                return Ok(());
            }
            let args = FileCreateArgs::make_list_dir();
            let res = inner
                .op("smb opendir", inner.tree().create(&inner.root, &args))
                .await?;
            match res {
                Resource::Directory(dir) => {
                    let _ = inner.op("smb close", dir.close()).await;
                    Ok(())
                }
                other => {
                    inner.close_resource(other).await;
                    Err(TransferError::NotFound(format!(
                        "not a directory: {}",
                        inner.root
                    )))
                }
            }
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
            let path = inner.resolve_jailed(key)?;
            inner.remove_raw(&path, key.as_str()).await
        })?
    }
}

impl DestEndpoint for SmbEndpoint {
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
        let (part_path, file) = block_on(async {
            inner.ensure_parent_of(hint).await?;
            let path = inner.resolve_under(&part_key);
            let access = FileAccessMask::new()
                .with_file_write_data(true)
                .with_file_write_attributes(true)
                .with_file_read_attributes(true)
                .with_delete(true)
                .with_synchronize(true);
            let args = FileCreateArgs::make_open_existing(access)
                .with_disposition(CreateDisposition::Create)
                .with_attributes(FileAttributes::new().with_normal(true))
                .with_options(CreateOptions::new().with_non_directory_file(true));
            let res = inner
                .op("smb stage open", inner.tree().create(&path, &args))
                .await?;
            let Resource::File(file) = res else {
                inner.close_resource(res).await;
                return Err(TransferError::Io(
                    format!("smb stage open: '{path}' is not a file"),
                    false,
                ));
            };
            Ok::<_, TransferError>((path, file))
        })??;
        Ok(Box::new(SmbSink {
            ep: self.clone(),
            part_path,
            file: Some(file),
            written: 0,
            synced: false,
            rename_attempted: false,
            committed: false,
        }))
    }
}

struct SmbByteSource {
    inner: Arc<SmbInner>,
    file: Option<SmbFile>,
    len: u64,
}

impl ByteSource for SmbByteSource {
    fn len(&self) -> Option<u64> {
        Some(self.len)
    }
    fn is_seekable(&self) -> bool {
        true
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> ImgResult<usize> {
        let want = read_want(Some(self.len), off, buf.len());
        if want == 0 {
            return Ok(0);
        }
        let file = self
            .file
            .as_ref()
            .expect("SmbByteSource file active until Drop");
        let out = &mut buf[..want];
        let res = block_on(async {
            let mut done = 0usize;
            while done < want {
                let step = (want - done).min(self.inner.max_read_len);
                let pos = off + done as u64;
                let n = timed(self.inner.timeout, "smb read", async {
                    loop {
                        match file
                            .read_block(&mut out[done..done + step], pos, None, false)
                            .await
                        {
                            Ok(n) => return Ok(n),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(io_err("smb read", e)),
                        }
                    }
                })
                .await?;
                if n == 0 {
                    break;
                }
                done += n;
            }
            Ok(done)
        });
        res.and_then(|r| r).map_err(|e| transfer_to_img(e, off))
    }
}

impl Drop for SmbByteSource {
    fn drop(&mut self) {
        let Some(file) = self.file.take() else {
            return;
        };
        let t = cleanup_timeout(self.inner.timeout);
        let _ = block_on(async move {
            let _ = tokio::time::timeout(t, file.close()).await;
            drop(file);
        });
    }
}

struct SmbSink {
    ep: SmbEndpoint,
    part_path: String,
    file: Option<SmbFile>,
    written: u64,
    synced: bool,
    rename_attempted: bool,
    committed: bool,
}

impl SmbSink {
    fn flush_file(&mut self) -> Result<()> {
        if self.synced {
            return Ok(());
        }
        if let Some(f) = &self.file {
            let timeout = self.ep.0.timeout;
            block_on(timed(timeout, "smb flush", async {
                f.flush().await.map_err(|e| io_err("smb flush", e))
            }))??;
        }
        self.synced = true;
        Ok(())
    }
}

impl ByteSink for SmbSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let off = self.written;
        let Some(f) = &self.file else {
            return Err(transfer_to_img(
                TransferError::Io("smb write on closed staging handle".into(), false),
                off,
            ));
        };
        self.synced = false;
        let inner = &self.ep.0;
        let res = block_on(async {
            let (mut done, mut pos) = (0usize, off);
            while done < chunk.len() {
                let step = (chunk.len() - done).min(inner.max_write_len);
                let n = timed(inner.timeout, "smb write", async {
                    loop {
                        match f.write_block(&chunk[done..done + step], pos, None).await {
                            Ok(n) => return Ok(n),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(io_err("smb write", e)),
                        }
                    }
                })
                .await?;
                if n == 0 || n > step {
                    return Err(TransferError::Io(
                        format!("smb write: invalid byte count {n} for {step}-byte chunk"),
                        n == 0,
                    ));
                }
                done += n;
                pos = pos.saturating_add(n as u64);
            }
            Ok::<_, TransferError>(pos)
        });
        self.written = res.and_then(|r| r).map_err(|e| transfer_to_img(e, off))?;
        Ok(())
    }
    fn finish(&mut self) -> ImgResult<()> {
        self.flush_file()
            .map_err(|e| transfer_to_img(e, self.written))
    }
}

impl StageCommitOps for SmbSink {
    fn ensure_parent(&mut self, target: &RelPath) -> Result<()> {
        block_on(self.ep.0.ensure_parent_of(target))?
    }
    fn rename_to(&mut self, target: &RelPath, replace: bool) -> Result<bool> {
        if replace {
            // Reject replacing a reparse point (symlink) with PathTraversal.
            let _ = self.ep.stat_key(target)?;
        }
        let Some(f) = &self.file else {
            return Err(TransferError::Io(
                "smb rename on closed staging handle".into(),
                false,
            ));
        };
        let dst = self.ep.0.resolve_under(target);
        let timeout = self.ep.0.timeout;
        let info = FileRenameInformation {
            replace_if_exists: replace.into(),
            root_directory: 0,
            file_name: dst.into(),
        };
        // Once a rename is sent, a timed-out reply may leave the open handle pointing at `dst`;
        // Drop must then close and unlink strictly by `part_path` instead of `mark_for_deletion`.
        self.rename_attempted = true;
        let res = block_on(timed(timeout, "smb rename", async {
            match f.set_info(info).await {
                Ok(()) => Ok(true),
                Err(e)
                    if !replace
                        && smb_status(&e).and_then(|c| Status::try_from(c).ok())
                            == Some(Status::ObjectNameCollision) =>
                {
                    Ok(false)
                }
                Err(e) => Err(smb_err("smb rename", e)),
            }
        }))??;
        if res {
            self.committed = true;
        }
        Ok(res)
    }
    fn stat_file(&mut self, target: &RelPath) -> Result<Option<EntryMeta>> {
        self.ep.stat_key(target)
    }
    fn hash_file(&mut self, target: &RelPath) -> Result<(AssetId, u64)> {
        let mut opened = self.ep.open_stream(target)?;
        hash_reader(&mut opened.reader).map_err(|e| io_err("smb hash", e))
    }
}

impl StagedSink for SmbSink {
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
        self.flush_file()?;
        let outcome = commit_staged(&mut *self, key, expected, hash, col)?;
        if self.committed
            && let Some(f) = self.file.take()
        {
            let inner = &self.ep.0;
            block_on(async move {
                let r = inner.op("smb close", f.close()).await;
                drop(f);
                r
            })??;
        }
        Ok(outcome)
    }
}

impl Drop for SmbSink {
    fn drop(&mut self) {
        let inner = &self.ep.0;
        let t = cleanup_timeout(inner.timeout);
        let file = self.file.take();
        let remove = !self.committed;
        let delete_by_handle = remove && !self.rename_attempted;
        if file.is_none() && !remove {
            return;
        }
        let part = &self.part_path;
        let _ = block_on(async {
            let mut deleted = false;
            if let Some(f) = file {
                let marked = delete_by_handle
                    && matches!(
                        tokio::time::timeout(t, f.mark_for_deletion()).await,
                        Ok(Ok(()))
                    );
                let closed = matches!(tokio::time::timeout(t, f.close()).await, Ok(Ok(())));
                deleted = marked && closed;
            }
            if remove && !deleted {
                let _ = tokio::time::timeout(t, inner.remove_raw(part, part)).await;
            }
        });
    }
}

fn join_smb(base: &str, rel: &str) -> String {
    if base.is_empty() {
        rel.to_owned()
    } else if rel.is_empty() {
        base.to_owned()
    } else {
        format!("{base}\\{rel}")
    }
}

fn filetime_to_unix_ns(ticks: u64) -> Option<i64> {
    if ticks == 0 {
        return None;
    }
    let ns = (i128::from(ticks) - FILETIME_UNIX_EPOCH_TICKS).checked_mul(100)?;
    i64::try_from(ns).ok()
}

fn smb_status(e: &SmbError) -> Option<u32> {
    match e {
        SmbError::UnexpectedMessageStatus(c) | SmbError::ReceivedErrorMessage(c, _) => Some(*c),
        _ => None,
    }
}

fn smb_err(ctx: &str, e: SmbError) -> TransferError {
    if let Some(code) = smb_status(&e) {
        let msg = format!("{ctx}: {e}");
        if code == STATUS_NO_SUCH_FILE {
            return TransferError::NotFound(msg);
        }
        if code == STATUS_NOT_A_DIRECTORY {
            return TransferError::Io(msg, false);
        }
        if let Ok(st) = Status::try_from(code) {
            return match st {
                Status::ObjectNameNotFound
                | Status::ObjectPathNotFound
                | Status::BadNetworkName
                | Status::NoSuchDevice => TransferError::NotFound(msg),
                Status::ObjectNameCollision => TransferError::Collision(msg),
                Status::StoppedOnSymlink => TransferError::PathTraversal(msg),
                Status::AccessDenied
                | Status::LogonFailure
                | Status::ObjectNameInvalid
                | Status::FileIsADirectory
                | Status::InvalidInfoClass => TransferError::Io(msg, false),
                Status::NotImplemented => TransferError::Unsupported(msg),
                Status::SharingViolation => TransferError::Io(msg, true),
                _ => TransferError::Io(msg, true),
            };
        }
        return TransferError::Io(msg, false);
    }
    match e {
        SmbError::IoError(ioe) => io_err(ctx, ioe),
        SmbError::NotFound(m) => TransferError::NotFound(format!("{ctx}: {m}")),
        SmbError::InvalidConfiguration(m) | SmbError::InvalidArgument(m) => {
            TransferError::InvalidConfig(format!("{ctx}: {m}"))
        }
        SmbError::UnsupportedOperation(m) => TransferError::Unsupported(format!("{ctx}: {m}")),
        SmbError::Cancelled(r) => TransferError::Cancelled(r.to_owned()),
        SmbError::MissingPermissions(_)
        | SmbError::SspiError(_)
        | SmbError::UnsupportedAuthenticationMechanism(_)
        | SmbError::SignatureVerificationFailed
        | SmbError::NegotiationError(_) => TransferError::Io(format!("{ctx}: {e}"), false),
        SmbError::OperationTimeout(_, _)
        | SmbError::ConnectionStopped
        | SmbError::TransportError(_) => TransferError::Io(format!("{ctx}: {e}"), true),
        other => TransferError::Io(format!("{ctx}: {other}"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smb::connection::TransformError;

    #[test]
    fn setup_sign_verify_race_predicate_matches_only_incoming_sign_verify() {
        let race = SmbError::TranformFailed(TransformError {
            outgoing: false,
            phase: TransformPhase::SignVerify,
            session_id: Some(1),
            why: "Failed to verify incoming message!",
            msg_id: Some(2),
        });
        assert!(is_setup_sign_verify_race(&race));

        let outgoing = SmbError::TranformFailed(TransformError {
            outgoing: true,
            phase: TransformPhase::SignVerify,
            session_id: Some(1),
            why: "Message is required to be signed, but no channel is set up!",
            msg_id: Some(2),
        });
        assert!(!is_setup_sign_verify_race(&outgoing));

        let decrypt = SmbError::TranformFailed(TransformError {
            outgoing: false,
            phase: TransformPhase::EncryptDecrypt,
            session_id: Some(1),
            why: "decrypt",
            msg_id: Some(3),
        });
        assert!(!is_setup_sign_verify_race(&decrypt));
        assert!(!is_setup_sign_verify_race(
            &SmbError::SignatureVerificationFailed
        ));
    }
}
