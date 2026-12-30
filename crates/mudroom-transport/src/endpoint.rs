use std::path::{Path, PathBuf};
use std::{io::Read, sync::Arc};

use libimg_io::{ByteSink, ByteSource};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointUri, EntryMeta, RelPath, Result, TransferError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingResult {
    NotModified,
    Entries {
        entries: Vec<EntryMeta>,
        etag: Option<String>,
    },
}
pub struct OpenedStream {
    pub reader: Box<dyn Read + Send>,
    pub meta: EntryMeta,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    Committed(RelPath, u64),
    SkippedSameHash(RelPath),
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RangeFallbackPolicy {
    #[default]
    Fail,
    BufferFull(u64),
}

/// Two-phase [`ByteSink`] whose uncommitted drop discards staging data without publishing.
pub trait StagedSink: ByteSink {
    fn bytes_written(&self) -> u64;
    fn local_stage(&mut self) -> Option<(&Path, &mut u64)> {
        None
    }
    fn commit(
        self: Box<Self>,
        key: &RelPath,
        expected: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> Result<CommitOutcome>;
    fn abort(self: Box<Self>) {}
}

pub trait SourceEndpoint: Send + Sync {
    fn uri(&self) -> &EndpointUri;
    fn concurrency(&self) -> usize {
        8
    }
    fn list(&self, if_none_match: Option<&str>) -> Result<ListingResult>;
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>>;
    fn open_stream(&self, key: &RelPath) -> Result<OpenedStream>;
    fn open_random(&self, key: &RelPath) -> Result<Arc<dyn ByteSource>>;
    fn open_random_checked(&self, k: &RelPath, _et: Option<&str>) -> Result<Arc<dyn ByteSource>> {
        self.open_random(k)
    }
    fn local_path(&self, _key: &RelPath) -> Option<PathBuf> {
        None
    }
    fn remove(&self, _key: &RelPath) -> Result<()> {
        Err(TransferError::Unsupported(format!("remove {}", self.uri())))
    }
}

pub trait DestEndpoint: Send + Sync {
    fn uri(&self) -> &EndpointUri;
    fn concurrency(&self) -> usize {
        8
    }
    fn stat(&self, key: &RelPath) -> Result<Option<EntryMeta>>;
    fn open_staged(&self, hint_key: &RelPath) -> Result<Box<dyn StagedSink>>;
}
