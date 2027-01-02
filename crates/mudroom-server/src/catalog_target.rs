use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use mudroom_catalog::{
    CanonicalCatalogSnapshot, CatalogEvent, CatalogState, HlcClock, LibraryStore,
    resolve_library_path,
};

use crate::config::load_default_config;

pub enum CatalogTarget {
    Library(LibraryStore),
    CanonicalFile(PathBuf, Box<CanonicalCatalogSnapshot>),
}

impl CatalogTarget {
    pub fn open_existing(path_opt: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        let cfg = load_default_config()?;
        let mut path = match path_opt {
            Some(p) => p.to_path_buf(),
            None => resolve_library_path(None, Some(&cfg.config)),
        };
        if path.is_dir() {
            path = path.join("library.sqlite");
        }
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            let snap = CanonicalCatalogSnapshot::read_from_file(&path)
                .with_context(|| format!("read canonical catalog {}", path.display()))?;
            let root = path.parent().map(Path::to_path_buf);
            return Ok((Self::CanonicalFile(path, Box::new(snap)), root));
        }
        let lib = LibraryStore::open_existing(&path)
            .with_context(|| format!("open SQLite library {}", path.display()))?;
        let root = path.parent().map(Path::to_path_buf);
        Ok((Self::Library(lib), root))
    }

    pub fn open(path_opt: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        Self::open_existing(path_opt)
    }

    pub fn load_state_and_events(&self) -> Result<(CatalogState, Vec<CatalogEvent>)> {
        match self {
            Self::Library(l) => {
                let state = l.load_state()?;
                let events = l.pull_events_since(&BTreeMap::new())?;
                Ok((state, events))
            }
            Self::CanonicalFile(_, snap) => Ok((snap.state.clone(), Vec::new())),
        }
    }

    pub fn new_clock(&self, state: &CatalogState, now_ms: i64) -> Result<HlcClock> {
        match self {
            Self::Library(l) => {
                let (mut clock, _) = l.next_clock()?;
                let actor = clock.last().actor_id.clone();
                if let Some(wm) = state.actor_watermarks.get(&actor) {
                    clock.receive(now_ms, wm);
                }
                Ok(clock)
            }
            Self::CanonicalFile(_, _) => {
                let actor = mudroom_catalog::ActorId::parse("cli-edit").expect("static actor");
                let mut clock = HlcClock::new(actor.clone(), now_ms);
                if let Some(wm) = state.actor_watermarks.get(&actor) {
                    clock.receive(now_ms, wm);
                }
                Ok(clock)
            }
        }
    }

    pub fn commit_events(
        &mut self,
        events: &[CatalogEvent],
        next_state: &CatalogState,
    ) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        match self {
            Self::Library(l) => {
                l.append_events(events)?;
            }
            Self::CanonicalFile(path, snap) => {
                let updated =
                    CanonicalCatalogSnapshot::new(next_state.clone(), snap.exported_at.clone())?;
                updated.write_to_file(path)?;
                **snap = updated;
            }
        }
        Ok(())
    }
}

pub fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub struct MudroomIoPublishDest {
    pub dest: Arc<dyn mudroom_io::DestEndpoint>,
    pub sanitized_base_uri: String,
}

impl mudroom_catalog::PublishDestination for MudroomIoPublishDest {
    fn publish_item(
        &mut self,
        rendered: &mudroom_catalog::RenderedPublishAsset,
        _prior: Option<&mudroom_catalog::PublishRecord>,
    ) -> mudroom_catalog::Result<mudroom_catalog::PublishUploadReceipt> {
        let rel = mudroom_core::RelPath::parse(&rendered.rel_filename)
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        let mut sink = self
            .dest
            .open_staged(&rel)
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        sink.write_chunk(&rendered.image_bytes)
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        sink.finish()
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        let expected = u64::try_from(rendered.image_bytes.len()).unwrap_or(u64::MAX);
        let outcome = sink
            .commit(
                &rel,
                expected,
                rendered.asset_id,
                mudroom_core::CollisionPolicy::Overwrite,
            )
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        let committed_rel = match outcome {
            mudroom_io::CommitOutcome::Committed(r, _)
            | mudroom_io::CommitOutcome::SkippedSameHash(r) => r,
        };
        if let Some(ref xmp) = rendered.sidecar_xmp {
            let stem = rel
                .as_str()
                .rsplit_once('.')
                .map_or(rel.as_str(), |(s, _)| s);
            let xmp_name = format!("{stem}.xmp");
            if let Ok(xmp_rel) = mudroom_core::RelPath::parse(&xmp_name)
                && let Ok(mut xsink) = self.dest.open_staged(&xmp_rel)
                && xsink.write_chunk(xmp.as_bytes()).is_ok()
                && xsink.finish().is_ok()
            {
                let x_len = u64::try_from(xmp.len()).unwrap_or(u64::MAX);
                let _ = xsink.commit(
                    &xmp_rel,
                    x_len,
                    rendered.asset_id,
                    mudroom_core::CollisionPolicy::Overwrite,
                );
            }
        }
        let base = self.sanitized_base_uri.trim_end_matches('/');
        Ok(mudroom_catalog::PublishUploadReceipt {
            remote_item_id: Some(committed_rel.as_str().to_owned()),
            remote_url: Some(mudroom_catalog::sanitize_publish_uri(&format!(
                "{base}/{committed_rel}"
            ))),
        })
    }
}
