use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use libimg_core::ImgResult;
use libimg_io::{ByteSink, ByteSource, FileSource};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta, MAX_COLLISION_SUFFIX,
    RelPath, Result, TransferError,
};
use url::Url;
use walkdir::WalkDir;

use crate::{
    CommitOutcome, DestEndpoint, ListingResult, OpenedStream, STAGING_PREFIX, SourceEndpoint,
    StagedSink, TempStage, hash_file, img_err, io_err, system_time_to_ns,
};

#[derive(Debug, Clone)]
pub struct FileEndpoint {
    uri: EndpointUri,
    root: PathBuf,
    canon: Option<PathBuf>,
    single: Option<String>,
}

impl FileEndpoint {
    pub fn from_uri(uri: &EndpointUri) -> Result<Self> {
        let bad = || TransferError::InvalidUri(format!("bad file URI: {uri}"));
        if uri.scheme() != EndpointScheme::File {
            return Err(bad());
        }
        let u = Url::parse(uri.as_str()).map_err(|_| bad())?;
        Self::from_path(u.to_file_path().map_err(|()| bad())?)
    }
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if p.as_os_str().is_empty() {
            return Err(TransferError::InvalidUri("empty file path".into()));
        }
        let root = std::path::absolute(p).map_err(|e| io_err("abs path", e))?;
        let bad = || TransferError::InvalidUri(format!("bad path: {root:?}"));
        let url = Url::from_file_path(&root).map_err(|()| bad())?;
        let uri = EndpointUri::parse(url.as_str())?;
        let single = if fs::metadata(&root).is_ok_and(|m| m.is_file()) {
            let n = root.file_name().and_then(|n| n.to_str()).ok_or_else(bad)?;
            Some(RelPath::parse(n)?.to_string())
        } else {
            None
        };
        let canon = fs::canonicalize(&root).ok();
        Ok(Self {
            uri,
            root,
            canon,
            single,
        })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub(crate) fn is_root(&self, p: &Path) -> bool {
        p == self.root || self.canon.as_deref() == Some(p)
    }
    pub fn resolve_jailed(&self, key: &RelPath) -> Result<PathBuf> {
        if let Some(s) = &self.single {
            if key.as_str() == s {
                return Ok(self.root.clone());
            }
            return Err(TransferError::NotFound(format!(
                "{:?} lacks {key}",
                self.root
            )));
        }
        resolve_under(&self.root, key)
    }
    pub(crate) fn rel_key_for_path(&self, path: &Path) -> Option<RelPath> {
        if let Some(s) = &self.single {
            return self.is_root(path).then(|| RelPath::parse(s).ok())?;
        }
        let r1 = path.strip_prefix(&self.root).ok();
        let rel = r1.or_else(|| path.strip_prefix(self.canon.as_deref()?).ok())?;
        let mut parts = Vec::new();
        for c in rel.components() {
            let Component::Normal(s) = c else { return None };
            parts.push(s.to_str()?);
        }
        let key = RelPath::parse(&parts.join("/")).ok()?;
        (!key.file_name().starts_with(STAGING_PREFIX)).then_some(key)
    }
    fn stat_key(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        let p = self.resolve_jailed(key)?;
        let res = match self.single {
            Some(_) => fs::metadata(&p),
            None => fs::symlink_metadata(&p),
        };
        match res {
            Ok(m) if m.is_file() => Ok(Some(meta_entry(key.to_string(), &m))),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(format!("stat {p:?}"), e)),
        }
    }
}

fn resolve_under(root: &Path, key: &RelPath) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in key.components() {
        cur.push(comp);
        if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            let m = format!("symlink '{comp}' in '{key}'");
            return Err(TransferError::PathTraversal(m));
        }
    }
    Ok(cur)
}

fn meta_entry(key: String, m: &fs::Metadata) -> EntryMeta {
    EntryMeta {
        key,
        size_bytes: Some(m.len()),
        mtime_ns: m.modified().ok().and_then(system_time_to_ns),
        ..Default::default()
    }
}

impl SourceEndpoint for FileEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn list(&self, _: Option<&str>) -> Result<ListingResult> {
        if let Some(s) = &self.single {
            let m = fs::metadata(&self.root).map_err(|e| io_err("stat", e))?;
            let entries = vec![meta_entry(s.clone(), &m)];
            return Ok(ListingResult::Entries {
                entries,
                etag: None,
            });
        }
        if !self.root.exists() {
            return Err(TransferError::NotFound(self.root.display().to_string()));
        }
        let werr = |e: walkdir::Error| TransferError::Io(format!("walk: {e}"), false);
        let mut entries = Vec::new();
        for item in WalkDir::new(&self.root).follow_links(false) {
            let de = item.map_err(werr)?;
            if de.file_type().is_file()
                && let Some(key) = self.rel_key_for_path(de.path())
            {
                entries.push(meta_entry(key.to_string(), &de.metadata().map_err(werr)?));
            }
        }
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(ListingResult::Entries {
            entries,
            etag: None,
        })
    }
    fn probe(&self) -> Result<()> {
        let m = fs::metadata(&self.root).map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                TransferError::NotFound(self.root.display().to_string())
            } else {
                io_err("stat", e)
            }
        })?;
        if self.single.is_some() {
            if !m.is_file() {
                return Err(TransferError::NotFound(format!(
                    "not a file: {}",
                    self.root.display()
                )));
            }
            File::open(&self.root).map_err(|e| io_err("open", e))?;
            return Ok(());
        }
        if !m.is_dir() {
            return Err(TransferError::NotFound(format!(
                "not a directory: {}",
                self.root.display()
            )));
        }
        fs::read_dir(&self.root).map_err(|e| io_err("read_dir", e))?;
        Ok(())
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        self.stat_key(key)
    }
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream> {
        let p = self.resolve_jailed(key)?;
        let f = File::open(&p).map_err(|e| io_err(format!("open {p:?}"), e))?;
        let m = f.metadata().map_err(|e| io_err(format!("stat {p:?}"), e))?;
        if !m.is_file() {
            return Err(TransferError::NotFound(format!("not a file: {key}")));
        }
        let (reader, meta) = (Box::new(f), meta_entry(key.to_string(), &m));
        Ok(OpenedStream { reader, meta })
    }
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>> {
        let p = self.resolve_jailed(key)?;
        Ok(Arc::new(
            FileSource::open(&p).map_err(|e| img_err("open", e))?,
        ))
    }
    fn local_path(&self, key: &RelPath) -> Option<PathBuf> {
        self.resolve_jailed(key).ok()
    }
    fn remove(&self, key: &RelPath) -> Result<()> {
        let p = self.resolve_jailed(key)?;
        fs::remove_file(&p).map_err(|e| io_err(format!("remove {p:?}"), e))
    }
}

impl DestEndpoint for FileEndpoint {
    fn uri(&self) -> &EndpointUri {
        &self.uri
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        self.stat_key(key)
    }
    fn open_staged(&self, hint: &RelPath) -> Result<Box<dyn StagedSink>> {
        if self.single.is_some() {
            let m = format!("dest is a file: {:?}", self.root);
            return Err(TransferError::InvalidConfig(m));
        }
        let target = resolve_under(&self.root, hint)?;
        let dir = target.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir).map_err(|e| io_err("mkdir", e))?;
        let mut b = tempfile::Builder::new();
        let tmp = b.prefix(STAGING_PREFIX).tempfile_in(dir);
        let stage = TempStage {
            tmp: tmp.map_err(|e| io_err("stage", e))?,
            written: 0,
        };
        Ok(Box::new(FileSink {
            root: self.root.clone(),
            stage,
        }))
    }
}

struct FileSink {
    root: PathBuf,
    stage: TempStage,
}
impl ByteSink for FileSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        self.stage.write(chunk)
    }
    fn finish(&mut self) -> ImgResult<()> {
        self.stage.flush(true)
    }
}
impl StagedSink for FileSink {
    fn bytes_written(&self) -> u64 {
        self.stage.written
    }
    fn local_stage(&mut self) -> Option<(&Path, &mut u64)> {
        Some((self.stage.tmp.path(), &mut self.stage.written))
    }
    fn commit(
        self: Box<Self>,
        key: &RelPath,
        expected: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> Result<CommitOutcome> {
        self.stage.check_len(key, expected)?;
        let (mut tmp, written) = (self.stage.tmp, self.stage.written);
        let path = resolve_under(&self.root, key)?;
        if let Some(d) = path.parent().filter(|d| Some(*d) != tmp.path().parent()) {
            fs::create_dir_all(d).map_err(|e| io_err("mkdir", e))?;
        }
        if col == CollisionPolicy::Overwrite {
            tmp.persist(&path).map_err(|e| io_err("persist", e.error))?;
            return Ok(CommitOutcome::Committed(key.clone(), written));
        }
        let (mut cand, mut n) = (key.clone(), 0u32);
        loop {
            let p = if n == 0 {
                path.clone()
            } else {
                resolve_under(&self.root, &cand)?
            };
            let err = match tmp.persist_noclobber(&p) {
                Ok(_) => return Ok(CommitOutcome::Committed(cand, written)),
                Err(e) if e.error.kind() == ErrorKind::AlreadyExists => e,
                Err(e) => return Err(io_err("persist", e.error)),
            };
            match col {
                CollisionPolicy::AutoSuffix if n < MAX_COLLISION_SUFFIX => {
                    (tmp, n) = (err.file, n + 1);
                    cand = key.with_numeric_suffix(n)?;
                }
                CollisionPolicy::SkipIfSameHash => {
                    let m = fs::symlink_metadata(&p).map_err(|e| io_err("stat", e))?;
                    if m.is_file()
                        && m.len() == expected
                        && hash_file(&p).map_err(|e| io_err("hash", e))? == (hash, expected)
                    {
                        return Ok(CommitOutcome::SkippedSameHash(cand));
                    }
                    return Err(TransferError::Collision(key.to_string()));
                }
                _ => return Err(TransferError::Collision(key.to_string())),
            }
        }
    }
}
