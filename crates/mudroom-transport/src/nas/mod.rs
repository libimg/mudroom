//! Pure-Rust network NAS transport adapters (`sftp://` and `smb://`).

pub mod sftp;
pub mod smb;

use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::BuildHasher;
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use libimg_core::{ImgError, IoErrorKind};
use libimg_io::ByteSource;
use mudroom_core::{
    AssetId, CollisionPolicy, EntryMeta, MAX_COLLISION_SUFFIX, RelPath, Result, TransferError,
    validate_single_segment,
};
use tokio::runtime::{Builder, Handle, Runtime};

use crate::{CommitOutcome, ListingResult, STAGING_PREFIX, to_img_io};

pub use sftp::SftpEndpoint;
pub use smb::SmbEndpoint;

pub(crate) const CLEANUP_TIMEOUT_CAP: Duration = Duration::from_secs(5);
static PART_SEQ: AtomicU64 = AtomicU64::new(1);
static RUNTIME: OnceLock<std::result::Result<Runtime, String>> = OnceLock::new();

pub(crate) fn runtime() -> Result<&'static Runtime> {
    let res = RUNTIME.get_or_init(|| {
        let workers = thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(2, 4);
        Builder::new_multi_thread()
            .worker_threads(workers)
            .thread_name("mudroom-nas")
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| format!("init NAS async runtime: {e}"))
    });
    res.as_ref()
        .map_err(|m| TransferError::Io(m.clone(), false))
}

/// Drive `fut` on the shared NAS runtime, even if called from inside another Tokio runtime.
pub(crate) fn block_on<F>(fut: F) -> Result<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    let rt = runtime()?;
    if Handle::try_current().is_ok() {
        let h = rt.handle().clone();
        Ok(thread::scope(|s| s.spawn(move || h.block_on(fut)).join())
            .map_err(|_| TransferError::Io("NAS runtime worker panicked".into(), true))?)
    } else {
        Ok(rt.block_on(fut))
    }
}

pub(crate) async fn timed<T>(
    timeout: Duration,
    ctx: &str,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| TransferError::Io(format!("{ctx}: timed out after {timeout:?}"), true))?
}

pub(crate) fn cleanup_timeout(timeout: Duration) -> Duration {
    timeout.min(CLEANUP_TIMEOUT_CAP)
}

pub(crate) fn read_secret_env(
    label: &str,
    var: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    let bad = |w| TransferError::InvalidConfig(format!("{label} env '{var}' {w}"));
    let val = env(var).ok_or_else(|| bad("is not set"))?;
    if val.is_empty() {
        return Err(bad("is empty"));
    }
    Ok(val)
}

pub(crate) fn resolve_user(
    scheme: &str,
    uri_user: Option<&str>,
    cfg_user: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    let non_empty = |s: Option<String>| s.filter(|v| !v.is_empty());
    uri_user
        .or(cfg_user)
        .map(str::to_owned)
        .or_else(|| non_empty(env("USER")))
        .or_else(|| non_empty(env("USERNAME")))
        .ok_or_else(|| {
            TransferError::InvalidConfig(format!(
                "{scheme}:// requires a username (in URI, --{scheme}-user, or USER)"
            ))
        })
}

pub(crate) fn staging_key(target: &RelPath) -> Result<RelPath> {
    let (pid, seq) = (std::process::id(), PART_SEQ.fetch_add(1, Ordering::Relaxed));
    let nonce = RandomState::new().hash_one((pid, seq));
    let name = format!("{STAGING_PREFIX}{pid}-{seq}-{nonce:016x}");
    let p = target.parent_dir();
    let sep = if p.is_empty() { "" } else { "/" };
    RelPath::parse(&format!("{p}{sep}{name}"))
}

pub(crate) fn join_rel(prefix: &str, name: &str) -> Option<RelPath> {
    if name.starts_with(STAGING_PREFIX) || validate_single_segment(name).is_err() {
        return None;
    }
    let s = if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    };
    RelPath::parse(&s).ok()
}

/// Sort entries and attach a deterministic synthetic `ETag` for `Watcher::start_remote` polling.
pub(crate) fn listing_result(
    mut entries: Vec<EntryMeta>,
    if_none_match: Option<&str>,
) -> ListingResult {
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    let mut h = blake3::Hasher::new();
    h.update(&(entries.len() as u64).to_le_bytes());
    for e in &entries {
        h.update(&(e.key.len() as u64).to_le_bytes());
        h.update(e.key.as_bytes());
        match e.size_bytes {
            Some(sz) => {
                h.update(&[1]);
                h.update(&sz.to_le_bytes());
            }
            None => {
                h.update(&[0]);
            }
        }
        match e.mtime_ns {
            Some(mt) => {
                h.update(&[1]);
                h.update(&mt.to_le_bytes());
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    let etag = format!("\"{}\"", h.finalize().to_hex());
    if if_none_match == Some(etag.as_str()) {
        ListingResult::NotModified
    } else {
        ListingResult::Entries {
            entries,
            etag: Some(etag),
        }
    }
}

pub(crate) fn transfer_to_img(e: TransferError, offset: u64) -> ImgError {
    let kind = match &e {
        TransferError::NotFound(_) => IoErrorKind::NotFound,
        TransferError::Io(_, false) => IoErrorKind::InvalidData,
        _ => IoErrorKind::Other,
    };
    to_img_io(kind, e.to_string(), Some(offset))
}

pub(crate) fn check_written(key: &RelPath, written: u64, expected: u64) -> Result<()> {
    if written != expected {
        return Err(TransferError::SizeMismatch(format!(
            "{key}: expected {expected}, got {written}"
        )));
    }
    Ok(())
}

pub(crate) fn clamp_io_len(negotiated: u64, default_len: usize, max_len: usize) -> usize {
    let cap = max_len.max(1);
    if negotiated == 0 {
        default_len.clamp(1, cap)
    } else {
        usize::try_from(negotiated).unwrap_or(cap).clamp(1, cap)
    }
}

pub(crate) fn read_want(len: Option<u64>, off: u64, buf_len: usize) -> usize {
    match len {
        Some(l) if off >= l => 0,
        Some(l) => buf_len.min((l - off).min(usize::MAX as u64) as usize),
        None => buf_len,
    }
}

/// Sequential [`Read`] adapter over a positional [`ByteSource`].
pub(crate) struct PositionalReader {
    src: Arc<dyn ByteSource>,
    pos: u64,
}
impl PositionalReader {
    pub(crate) fn new(src: Arc<dyn ByteSource>) -> Self {
        Self { src, pos: 0 }
    }
}
impl Read for PositionalReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self
            .src
            .read_at(self.pos, buf)
            .map_err(|e| io::Error::other(e.to_string()))?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

/// Protocol-specific hooks used by [`commit_staged`] to resolve [`CollisionPolicy`].
pub(crate) trait StageCommitOps {
    fn ensure_parent(&mut self, target: &RelPath) -> Result<()>;
    /// Atomically rename the staged file to `target`.
    /// When `replace` is `false`, returns `Ok(false)` if `target` already exists.
    fn rename_to(&mut self, target: &RelPath, replace: bool) -> Result<bool>;
    fn stat_file(&mut self, target: &RelPath) -> Result<Option<EntryMeta>>;
    fn hash_file(&mut self, target: &RelPath) -> Result<(AssetId, u64)>;
}

/// Shared two-phase commit preserving all four [`CollisionPolicy`] variants.
pub(crate) fn commit_staged(
    ops: &mut dyn StageCommitOps,
    key: &RelPath,
    expected: u64,
    hash: AssetId,
    col: CollisionPolicy,
) -> Result<CommitOutcome> {
    ops.ensure_parent(key)?;
    if col == CollisionPolicy::Overwrite {
        if ops.rename_to(key, true)? {
            return Ok(CommitOutcome::Committed(key.clone(), expected));
        }
        return Err(TransferError::Collision(key.to_string()));
    }
    let (mut cand, mut n) = (key.clone(), 0u32);
    loop {
        if ops.rename_to(&cand, false)? {
            return Ok(CommitOutcome::Committed(cand, expected));
        }
        match col {
            CollisionPolicy::AutoSuffix if n < MAX_COLLISION_SUFFIX => {
                n += 1;
                cand = key.with_numeric_suffix(n)?;
            }
            CollisionPolicy::SkipIfSameHash => {
                if let Some(meta) = ops.stat_file(&cand)?
                    && meta.size_bytes.is_none_or(|s| s == expected)
                    && ops.hash_file(&cand)? == (hash, expected)
                {
                    return Ok(CommitOutcome::SkippedSameHash(cand));
                }
                return Err(TransferError::Collision(key.to_string()));
            }
            _ => return Err(TransferError::Collision(key.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_rel_rejects_nested_and_staging_names() {
        for bad in [
            "",
            ".",
            "..",
            ".mudroom-part-1",
            "sub/.mudroom-part-1",
            "a/b",
            "a\\b",
            "C:foo",
        ] {
            assert_eq!(join_rel("", bad), None, "expected None for {bad:?}");
            assert_eq!(join_rel("dir", bad), None, "expected None for {bad:?}");
        }
        assert_eq!(join_rel("dir", "a.jpg").unwrap().as_str(), "dir/a.jpg");
    }

    #[test]
    fn clamp_io_len_bounds_default_when_zero() {
        assert_eq!(clamp_io_len(0, 32 * 1024, 4083), 4083);
        assert_eq!(clamp_io_len(0, 32 * 1024, 256 * 1024), 32 * 1024);
        assert_eq!(clamp_io_len(1024 * 1024, 32 * 1024, 262_131), 262_131);
        assert_eq!(clamp_io_len(0, 32 * 1024, 0), 1);
    }
}
