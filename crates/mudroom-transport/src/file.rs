use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use libimg_core::{ImgError, ImgResult, IoErrorKind};
use libimg_io::{ByteSink, ByteSource, FileSource, RangeCoalescer};
use mudroom_core::transform::MAX_COLLISION_SUFFIX;
use mudroom_core::{
    AssetId, CollisionPolicy, ConcurrencyHint, EndpointScheme, EndpointUri, EntryMeta, RelPath,
    TransferError,
};
use tempfile::{Builder as TempBuilder, NamedTempFile};
use url::Url;
use walkdir::WalkDir;

use crate::endpoint::{
    CoalescedByteSource, CommitOutcome, DestEndpoint, ListingResult, OpenedStream, SourceEndpoint,
    StagedSink,
};
use crate::journal::{hash_file, system_time_to_ns};
use crate::{STAGING_PREFIX, img_error_to_transfer, io_error};

/// Local/mounted filesystem (`file://`) source and destination endpoint.
///
/// Supports both directory roots and single-file source roots. Writes always
/// stage to a sibling `.mudroom-part-*` temp file, `fsync` on `finish`, verify
/// exact byte counts, and atomically rename on `commit`.
#[derive(Debug, Clone)]
pub struct FileEndpoint {
    uri: EndpointUri,
    root: PathBuf,
    canonical_root: Option<PathBuf>,
    single_file_name: Option<String>,
    concurrency: ConcurrencyHint,
}

impl FileEndpoint {
    /// Open a [`FileEndpoint`] from a `file://` [`EndpointUri`].
    pub fn from_uri(uri: &EndpointUri) -> Result<Self, TransferError> {
        if uri.scheme() != EndpointScheme::File {
            return Err(TransferError::InvalidUri(format!(
                "expected file:// URI, got {uri}"
            )));
        }
        let parsed = Url::parse(uri.as_str())
            .map_err(|e| TransferError::InvalidUri(format!("{uri}: {e}")))?;
        let root = parsed
            .to_file_path()
            .map_err(|()| TransferError::InvalidUri(format!("invalid local file path in {uri}")))?;
        let canonical_root = fs::canonicalize(&root).ok();
        let single_file_name = detect_single_file(&root)?;
        Ok(Self {
            uri: uri.clone(),
            root,
            canonical_root,
            single_file_name,
            concurrency: ConcurrencyHint::default_parallel(),
        })
    }

    /// Open a [`FileEndpoint`] from an absolute (or current-dir-resolved) local path.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, TransferError> {
        let abs =
            std::path::absolute(path.as_ref()).map_err(|e| io_error("resolve absolute path", e))?;
        let url = Url::from_file_path(&abs).map_err(|()| {
            TransferError::InvalidUri(format!(
                "cannot convert path to file:// URI: {}",
                abs.display()
            ))
        })?;
        let uri = EndpointUri::parse(url.as_str())?;
        Self::from_uri(&uri)
    }

    /// Override the endpoint's [`ConcurrencyHint`] (e.g. `Sequential(1)` for SD cards).
    pub fn with_concurrency(mut self, hint: ConcurrencyHint) -> Self {
        self.concurrency = hint;
        self
    }

    /// Root filesystem path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a validated [`RelPath`] strictly beneath `self.root`, rejecting
    /// symlink components that escape the root directory.
    pub fn resolve_jailed(&self, key: &RelPath) -> Result<PathBuf, TransferError> {
        if let Some(ref single) = self.single_file_name {
            if key.as_str() == single {
                return Ok(self.root.clone());
            }
            return Err(TransferError::NotFound(format!(
                "single-file source {} does not contain '{key}'",
                self.root.display()
            )));
        }
        resolve_under_root(&self.root, key)
    }

    /// Convert a path under `self.root` (or its canonicalized path, e.g. macOS
    /// FSEvents `/private/var/...` or symlinked roots) into a canonical
    /// [`RelPath`], skipping staging artifacts.
    pub(crate) fn rel_key_for_path(&self, path: &Path) -> Option<RelPath> {
        if let Some(ref single) = self.single_file_name {
            let matches_root = path == self.root || self.canonical_root.as_deref() == Some(path);
            return matches_root.then(|| RelPath::parse(single).ok())?;
        }
        let rel = path.strip_prefix(&self.root).ok().or_else(|| {
            self.canonical_root
                .as_deref()
                .and_then(|canon| path.strip_prefix(canon).ok())
        })?;
        let mut parts = Vec::new();
        for comp in rel.components() {
            let s = comp.as_os_str().to_str()?;
            if s.starts_with(STAGING_PREFIX) {
                return None;
            }
            parts.push(s);
        }
        if parts.is_empty() {
            return None;
        }
        RelPath::parse(&parts.join("/")).ok()
    }
}

fn detect_single_file(root: &Path) -> Result<Option<String>, TransferError> {
    match fs::metadata(root) {
        Ok(m) if m.is_file() => {
            let name = root.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
                TransferError::InvalidUri(format!("non-UTF-8 file name in {}", root.display()))
            })?;
            Ok(Some(name.to_owned()))
        }
        _ => Ok(None),
    }
}

fn resolve_under_root(root: &Path, key: &RelPath) -> Result<PathBuf, TransferError> {
    let mut cur = root.to_path_buf();
    for comp in key.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(TransferError::PathTraversal {
                input: key.to_string(),
                reason: format!("symlink component '{}' is forbidden inside jail", comp),
            });
        }
    }
    Ok(cur)
}

fn meta_to_entry(key: String, meta: &fs::Metadata) -> EntryMeta {
    EntryMeta {
        key,
        size_bytes: Some(meta.len()),
        mtime_ns: meta.modified().ok().and_then(system_time_to_ns),
        etag: None,
        blake3: None,
    }
}

impl SourceEndpoint for FileEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn concurrency_hint(&self) -> ConcurrencyHint {
        self.concurrency
    }

    fn range_coalescer(&self) -> RangeCoalescer {
        RangeCoalescer::local_nvme()
    }

    fn list(&self, _if_none_match: Option<&str>) -> Result<ListingResult, TransferError> {
        if let Some(ref single) = self.single_file_name {
            let meta = fs::metadata(&self.root)
                .map_err(|e| io_error(format!("stat {}", self.root.display()), e))?;
            return Ok(ListingResult::Entries {
                entries: vec![meta_to_entry(single.clone(), &meta)],
                etag: None,
            });
        }
        if !self.root.exists() {
            return Err(TransferError::NotFound(self.root.display().to_string()));
        }
        let mut entries = Vec::new();
        for item in WalkDir::new(&self.root)
            .follow_links(false)
            .sort_by_file_name()
        {
            let item = item.map_err(|e| {
                io_error(
                    format!("walk {}", self.root.display()),
                    e.into_io_error()
                        .unwrap_or_else(|| io::Error::other("walk error")),
                )
            })?;
            if !item.file_type().is_file() {
                continue;
            }
            let Some(rel) = self.rel_key_for_path(item.path()) else {
                continue;
            };
            let meta = item.metadata().map_err(|e| {
                io_error(
                    format!("stat {}", item.path().display()),
                    e.into_io_error()
                        .unwrap_or_else(|| io::Error::other("stat error")),
                )
            })?;
            entries.push(meta_to_entry(rel.to_string(), &meta));
        }
        Ok(ListingResult::Entries {
            entries,
            etag: None,
        })
    }

    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        let path = self.resolve_jailed(key)?;
        let meta_res = if self.single_file_name.is_some() {
            fs::metadata(&path)
        } else {
            fs::symlink_metadata(&path)
        };
        match meta_res {
            Ok(meta) if meta.is_file() => Ok(Some(meta_to_entry(key.to_string(), &meta))),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error(format!("stat {}", path.display()), e)),
        }
    }

    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream, TransferError> {
        let path = self.resolve_jailed(key)?;
        let file =
            File::open(&path).map_err(|e| io_error(format!("open {}", path.display()), e))?;
        let meta = file
            .metadata()
            .map_err(|e| io_error(format!("stat {}", path.display()), e))?;
        Ok(OpenedStream {
            reader: Box::new(file),
            meta: meta_to_entry(key.to_string(), &meta),
        })
    }

    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>, TransferError> {
        let path = self.resolve_jailed(key)?;
        let src = FileSource::open(&path)
            .map_err(|e| img_error_to_transfer(format!("open_random {}", path.display()), e))?;
        Ok(Arc::new(CoalescedByteSource::new(
            Arc::new(src),
            RangeCoalescer::local_nvme(),
            0,
        )))
    }

    fn remove(&self, key: &RelPath) -> Result<(), TransferError> {
        let path = self.resolve_jailed(key)?;
        fs::remove_file(&path).map_err(|e| io_error(format!("remove {}", path.display()), e))
    }
}

impl DestEndpoint for FileEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn concurrency_hint(&self) -> ConcurrencyHint {
        self.concurrency
    }

    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>, TransferError> {
        SourceEndpoint::stat(self, key)
    }

    fn open_staged(&self, hint_key: &RelPath) -> Result<Box<dyn StagedSink>, TransferError> {
        if self.single_file_name.is_some() {
            return Err(TransferError::InvalidConfig(format!(
                "destination {} is an existing regular file, expected a directory",
                self.root.display()
            )));
        }
        let target = resolve_under_root(&self.root, hint_key)?;
        let parent = target.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent)
            .map_err(|e| io_error(format!("mkdir {}", parent.display()), e))?;
        let tmp = TempBuilder::new()
            .prefix(STAGING_PREFIX)
            .tempfile_in(parent)
            .map_err(|e| io_error(format!("create staging file in {}", parent.display()), e))?;
        Ok(Box::new(FileStagedSink {
            root: self.root.clone(),
            label: format!("{}/{hint_key}", self.uri),
            tmp,
            written: 0,
        }))
    }
}

struct FileStagedSink {
    root: PathBuf,
    label: String,
    tmp: NamedTempFile,
    written: u64,
}

impl ByteSink for FileStagedSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        self.tmp.write_all(chunk).map_err(|e| ImgError::IoError {
            io_kind: IoErrorKind::from(e.kind()),
            message: format!("{}: {e}", self.label),
            offset: Some(self.written),
        })?;
        self.written = self.written.saturating_add(chunk.len() as u64);
        Ok(())
    }

    fn finish(&mut self) -> ImgResult<()> {
        self.tmp.flush().map_err(|e| ImgError::IoError {
            io_kind: IoErrorKind::from(e.kind()),
            message: format!("flush {}: {e}", self.label),
            offset: Some(self.written),
        })?;
        self.tmp
            .as_file()
            .sync_data()
            .map_err(|e| ImgError::IoError {
                io_kind: IoErrorKind::from(e.kind()),
                message: format!("fsync {}: {e}", self.label),
                offset: Some(self.written),
            })
    }

    fn label(&self) -> &str {
        &self.label
    }
}

impl StagedSink for FileStagedSink {
    fn as_byte_sink(&mut self) -> &mut dyn ByteSink {
        self
    }

    fn bytes_written(&self) -> u64 {
        self.written
    }

    fn commit(
        self: Box<Self>,
        final_key: &RelPath,
        expected_bytes: u64,
        expected_hash: AssetId,
        collision: CollisionPolicy,
    ) -> Result<CommitOutcome, TransferError> {
        if self.written != expected_bytes {
            return Err(TransferError::SizeMismatch {
                key: final_key.to_string(),
                expected: expected_bytes,
                actual: self.written,
            });
        }

        let final_path = resolve_under_root(&self.root, final_key)?;
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| io_error(format!("mkdir {}", parent.display()), e))?;
        }

        let written = self.written;
        match collision {
            CollisionPolicy::Overwrite => {
                self.tmp
                    .persist(&final_path)
                    .map_err(|e| io_error(format!("persist {}", final_path.display()), e.error))?;
                Ok(CommitOutcome::Committed {
                    key: final_key.clone(),
                    bytes_written: written,
                })
            }
            CollisionPolicy::Fail => match self.tmp.persist_noclobber(&final_path) {
                Ok(_) => Ok(CommitOutcome::Committed {
                    key: final_key.clone(),
                    bytes_written: written,
                }),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                    Err(TransferError::Collision {
                        dest_key: final_key.to_string(),
                        policy: CollisionPolicy::Fail,
                    })
                }
                Err(e) => Err(io_error(
                    format!("persist {}", final_path.display()),
                    e.error,
                )),
            },
            CollisionPolicy::SkipIfSameHash => match self.tmp.persist_noclobber(&final_path) {
                Ok(_) => Ok(CommitOutcome::Committed {
                    key: final_key.clone(),
                    bytes_written: written,
                }),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                    let (existing_hash, existing_len) = hash_file(&final_path).map_err(|err| {
                        io_error(format!("hash existing {}", final_path.display()), err)
                    })?;
                    if existing_len == expected_bytes && existing_hash == expected_hash {
                        Ok(CommitOutcome::SkippedSameHash {
                            key: final_key.clone(),
                        })
                    } else {
                        Err(TransferError::Collision {
                            dest_key: final_key.to_string(),
                            policy: CollisionPolicy::SkipIfSameHash,
                        })
                    }
                }
                Err(e) => Err(io_error(
                    format!("persist {}", final_path.display()),
                    e.error,
                )),
            },
            CollisionPolicy::AutoSuffix => {
                let mut tmp = self.tmp;
                let mut candidate = final_key.clone();
                let mut suffix = 0u32;
                loop {
                    let path = resolve_under_root(&self.root, &candidate)?;
                    match tmp.persist_noclobber(&path) {
                        Ok(_) => {
                            return Ok(CommitOutcome::Committed {
                                key: candidate,
                                bytes_written: written,
                            });
                        }
                        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                            tmp = e.file;
                            suffix += 1;
                            if suffix > MAX_COLLISION_SUFFIX {
                                return Err(TransferError::Collision {
                                    dest_key: final_key.to_string(),
                                    policy: CollisionPolicy::AutoSuffix,
                                });
                            }
                            candidate = final_key.with_numeric_suffix(suffix)?;
                        }
                        Err(e) => {
                            return Err(io_error(format!("persist {}", path.display()), e.error));
                        }
                    }
                }
            }
        }
    }

    fn abort(self: Box<Self>) {
        let _ = self.tmp.close();
    }
}
