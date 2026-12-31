//! Option D append-only gzipped NDJSON op-file & 256-shard checkpoint sync engine over `mudroom-io`.

use std::{
    collections::BTreeMap,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointScheme, EndpointUri, LocationId, MudroomConfig, RelPath,
    RepoRemote, RepoRole, RepoSyncStatus, SyncHealth, TransferError, WorkspaceDocKey,
    redact_uri_credentials,
};
use mudroom_io::{
    DestEndpoint, HttpConfig, ListingResult, SourceEndpoint, open_dest_with, open_source_with,
};
use serde::{Deserialize, Serialize};

use crate::{
    common::now_unix_ms,
    crdt::{
        AssetCrdt, CatalogEvent, CatalogState, CollectionCrdt, DEFAULT_MAX_NDJSON_BYTES,
        DEFAULT_MAX_SNAPSHOT_BYTES, HlcTimestamp, LinkSuggestionCrdt, LocationDefCrdt, LwwRegister,
        WorkspaceDocCrdt, decode_events_ndjson, encode_events_ndjson,
    },
    error::{CatalogError, Result},
    library::{LibraryInitOptions, LibraryStore},
    model::{ActorId, AssetAlias, AssetKey, CollectionId},
    store::{CatalogStateExt, CatalogStore},
};

pub const STORE_MANIFEST_NAME: &str = "manifest.json";
pub const STORE_OPS_DIR: &str = "ops";
pub const STORE_CKPT_DIR: &str = "ckpt";
const STORE_REMOTE_SCHEMA: u32 = 2;
const CKPT_GLOBALS_FILE: &str = "globals.ndjson.gz";
const CKPT_MANIFEST_FILE: &str = "manifest.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreRemoteManifest {
    pub schema: u32,
    pub catalog_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointManifest {
    pub schema: u32,
    pub catalog_id: String,
    pub actor_id: ActorId,
    pub created_at_ms: i64,
    #[serde(default)]
    pub covered_seq: BTreeMap<ActorId, u64>,
    #[serde(default)]
    pub covered_watermarks: BTreeMap<ActorId, HlcTimestamp>,
    pub globals_blake3: String,
    #[serde(default)]
    pub shards: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSyncReport {
    pub remote_name: String,
    pub redacted_uri: String,
    pub catalog_id: String,
    pub pushed_batches: usize,
    pub pushed_events: usize,
    pub pulled_batches: usize,
    pub pulled_events: usize,
    pub checkpoint_applied: bool,
    pub local_assets: usize,
    pub converged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreGcReport {
    pub remote_name: Option<String>,
    pub checkpoint_prefix: Option<String>,
    pub shards_written: usize,
    pub assets_checkpointed: usize,
    pub remote_ops_pruned: usize,
    pub local_events_pruned: usize,
    pub local_cache_pruned: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct CheckpointAssetRow {
    asset_id: AssetId,
    crdt: AssetCrdt,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum GlobalLine {
    Collection {
        id: CollectionId,
        crdt: Box<CollectionCrdt>,
    },
    LocationDef {
        id: LocationId,
        crdt: Box<LocationDefCrdt>,
    },
    Alias {
        from_id: AssetId,
        reg: LwwRegister<AssetAlias>,
    },
    LinkSuggestion {
        id: String,
        crdt: Box<LinkSuggestionCrdt>,
    },
    WorkspaceDoc {
        key: WorkspaceDocKey,
        crdt: Box<WorkspaceDocCrdt>,
    },
    Ext {
        ext: Box<CatalogStateExt>,
    },
}

#[derive(Debug, Clone)]
struct RemoteOpFile {
    key: String,
    hash: String,
    mtime_ns: Option<i64>,
}

#[derive(Debug, Clone)]
struct RemoteCkptRef {
    prefix: String,
    manifest_key: String,
    ts_ms: i64,
    actor: String,
}

#[derive(Debug, Default)]
struct RemoteScan {
    has_root_manifest: bool,
    ops: BTreeMap<ActorId, BTreeMap<u64, RemoteOpFile>>,
    ckpts: Vec<RemoteCkptRef>,
}

fn blake3_32(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex()[..32].to_owned()
}
fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn gzip_bytes(raw: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw)?;
    Ok(enc.finish()?)
}

fn gunzip_limited(gz: &[u8], max_bytes: usize, kind: &str) -> Result<Vec<u8>> {
    let mut dec = GzDecoder::new(gz);
    let mut out = Vec::new();
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    dec.by_ref().take(limit).read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(CatalogError::PayloadTooLarge {
            kind: kind.to_owned(),
            bytes: out.len(),
            max_bytes,
        });
    }
    Ok(out)
}

fn read_endpoint_bytes(
    src: &dyn SourceEndpoint,
    key: &RelPath,
    kind: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let mut opened = match src.open_stream(key) {
        Ok(s) => s,
        Err(TransferError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(CatalogError::from(e)),
    };
    let mut buf = Vec::new();
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    opened.reader.by_ref().take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(CatalogError::PayloadTooLarge {
            kind: kind.to_owned(),
            bytes: buf.len(),
            max_bytes,
        });
    }
    Ok(Some(buf))
}

fn write_endpoint_bytes(
    dest: &dyn DestEndpoint,
    key: &RelPath,
    bytes: &[u8],
    policy: CollisionPolicy,
) -> Result<()> {
    let mut sink = dest.open_staged(key)?;
    sink.write_chunk(bytes)
        .map_err(|e| CatalogError::Io(format!("write staged '{key}': {e}")))?;
    sink.finish()
        .map_err(|e| CatalogError::Io(format!("finish staged '{key}': {e}")))?;
    let hash = AssetId(blake3::hash(bytes));
    let _ = sink.commit(
        key,
        u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        hash,
        policy,
    )?;
    Ok(())
}

fn scan_remote(source: &dyn SourceEndpoint) -> Result<RemoteScan> {
    let entries = match source.list(None) {
        Ok(ListingResult::Entries { entries, .. }) => entries,
        Ok(ListingResult::NotModified) | Err(TransferError::NotFound(_)) => Vec::new(),
        Err(e) => return Err(CatalogError::from(e)),
    };
    let mut scan = RemoteScan::default();
    for entry in entries {
        let key = entry.key.trim_start_matches('/');
        if key == STORE_MANIFEST_NAME {
            scan.has_root_manifest = true;
        } else if let Some(rest) = key.strip_prefix("ops/") {
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() == 2
                && let Some(stem) = parts[1].strip_suffix(".ndjson.gz")
                && let Some((seq_s, hash_s)) = stem.split_once('-')
                && seq_s.len() == 12
                && seq_s.bytes().all(|b| b.is_ascii_digit())
                && hash_s.len() == 32
                && hash_s.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(actor) = ActorId::parse(parts[0])
                && let Ok(seq) = seq_s.parse::<u64>()
                && seq >= 1
            {
                let hash = hash_s.to_ascii_lowercase();
                let ops = scan.ops.entry(actor.clone()).or_default();
                if let Some(prev) = ops.get(&seq) {
                    if prev.hash != hash {
                        return Err(CatalogError::Conflict(format!(
                            "duplicate op-file conflict on remote for ({actor}, seq {seq}): {} vs {hash}",
                            prev.hash
                        )));
                    }
                    continue;
                }
                ops.insert(
                    seq,
                    RemoteOpFile {
                        key: key.to_owned(),
                        hash,
                        mtime_ns: entry.mtime_ns,
                    },
                );
            }
        } else if let Some(rest) = key.strip_prefix("ckpt/") {
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.len() == 3
                && parts[2] == CKPT_MANIFEST_FILE
                && ActorId::parse(parts[0]).is_ok()
                && let Ok(ts_ms) = parts[1].parse::<i64>()
            {
                scan.ckpts.push(RemoteCkptRef {
                    prefix: format!("ckpt/{}/{}", parts[0], parts[1]),
                    manifest_key: key.to_owned(),
                    ts_ms,
                    actor: parts[0].to_owned(),
                });
            }
        }
    }
    scan.ckpts
        .sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms).then_with(|| b.actor.cmp(&a.actor)));
    Ok(scan)
}

fn is_valid_shard_hex(s: &str) -> bool {
    s.len() == 2 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn next_ckpt_ts_ms(scan: &RemoteScan) -> i64 {
    let max_existing = scan.ckpts.iter().map(|c| c.ts_ms).max().unwrap_or(0);
    now_unix_ms().max(max_existing.saturating_add(1))
}

fn fetch_latest_ckpt_manifest(
    src: &dyn SourceEndpoint,
    scan: &RemoteScan,
) -> Result<Option<(RemoteCkptRef, CheckpointManifest)>> {
    for ckpt in &scan.ckpts {
        let Some(m_bytes) = read_endpoint_bytes(
            src,
            &RelPath::parse(&ckpt.manifest_key)?,
            "checkpoint manifest",
            1024 * 1024,
        )?
        else {
            continue;
        };
        let manifest: CheckpointManifest = serde_json::from_slice(&m_bytes)?;
        if manifest.schema != STORE_REMOTE_SCHEMA {
            return Err(CatalogError::Storage(format!(
                "unsupported checkpoint schema {} at '{}' (expected {})",
                manifest.schema, ckpt.manifest_key, STORE_REMOTE_SCHEMA
            )));
        }
        return Ok(Some((ckpt.clone(), manifest)));
    }
    Ok(None)
}

fn contiguous_remote_seqs(
    scan: &RemoteScan,
    ckpt_manifest: Option<&CheckpointManifest>,
) -> BTreeMap<ActorId, u64> {
    let mut seqs: BTreeMap<ActorId, u64> = ckpt_manifest
        .map(|m| m.covered_seq.clone())
        .unwrap_or_default();
    for (actor, seq_map) in &scan.ops {
        let cur = seqs.entry(actor.clone()).or_insert(0);
        for &seq in seq_map.keys() {
            if seq <= *cur {
                continue;
            }
            if seq == *cur + 1 {
                *cur = seq;
            } else {
                break;
            }
        }
    }
    seqs
}

fn checkpoint_needed(
    local_seqs: &BTreeMap<ActorId, u64>,
    scan: &RemoteScan,
    ckpt_manifest: Option<&CheckpointManifest>,
) -> bool {
    if scan.ops.iter().any(|(a, m)| {
        m.keys()
            .next()
            .is_some_and(|&s| s > local_seqs.get(a).copied().unwrap_or(0) + 1)
    }) {
        return true;
    }
    if let Some(m) = ckpt_manifest {
        for (actor, &cov) in &m.covered_seq {
            let have = local_seqs.get(actor).copied().unwrap_or(0);
            if cov > have {
                let ops_cover = scan
                    .ops
                    .get(actor)
                    .is_some_and(|ops| (have + 1..=cov).all(|s| ops.contains_key(&s)));
                if !ops_cover {
                    return true;
                }
            }
        }
        if m.covered_seq.is_empty() && scan.ops.is_empty() {
            return true;
        }
    } else if scan.ops.is_empty() && !scan.ckpts.is_empty() {
        return true;
    }
    false
}

fn decode_op_gz(gz: &[u8]) -> Result<Vec<CatalogEvent>> {
    let raw = gunzip_limited(gz, DEFAULT_MAX_NDJSON_BYTES, "op-file NDJSON")?;
    let s = String::from_utf8(raw)
        .map_err(|e| CatalogError::Io(format!("invalid UTF-8 in op-file: {e}")))?;
    decode_events_ndjson(&s)
}

fn fetch_and_verify_op(
    src: &dyn SourceEndpoint,
    rf: &RemoteOpFile,
) -> Result<(Vec<u8>, Vec<CatalogEvent>)> {
    let gz = read_endpoint_bytes(
        src,
        &RelPath::parse(&rf.key)?,
        "op-file",
        DEFAULT_MAX_NDJSON_BYTES,
    )?
    .ok_or_else(|| CatalogError::NotFound(format!("remote op-file '{}'", rf.key)))?;
    let actual = blake3_32(&gz);
    if actual != rf.hash {
        return Err(CatalogError::Storage(format!(
            "op-file blake3 mismatch for '{}': expected {}, got {actual}",
            rf.key, rf.hash
        )));
    }
    let events = decode_op_gz(&gz)?;
    Ok((gz, events))
}

fn fetch_latest_checkpoint(
    src: &dyn SourceEndpoint,
    scan: &RemoteScan,
) -> Result<Option<(CheckpointManifest, CatalogState)>> {
    for ckpt in &scan.ckpts {
        let Some(m_bytes) = read_endpoint_bytes(
            src,
            &RelPath::parse(&ckpt.manifest_key)?,
            "checkpoint manifest",
            1024 * 1024,
        )?
        else {
            continue;
        };
        let manifest: CheckpointManifest = serde_json::from_slice(&m_bytes)?;
        if manifest.schema != STORE_REMOTE_SCHEMA {
            return Err(CatalogError::Storage(format!(
                "unsupported checkpoint schema {} at '{}' (expected {})",
                manifest.schema, ckpt.manifest_key, STORE_REMOTE_SCHEMA
            )));
        }
        let mut state = CatalogState::new(&manifest.catalog_id)?;
        state.actor_watermarks = manifest.covered_watermarks.clone();
        // `covered_watermarks` is hydrated authoritatively by `GlobalLine::Ext` below; leaving it
        // empty on pre-v2 checkpoints without `Ext` prevents wiping active heads on merge.

        let Some(globals_gz) = read_endpoint_bytes(
            src,
            &RelPath::parse(&format!("{}/{CKPT_GLOBALS_FILE}", ckpt.prefix))?,
            "checkpoint globals",
            DEFAULT_MAX_SNAPSHOT_BYTES,
        )?
        else {
            continue;
        };
        if blake3_hex(&globals_gz) != manifest.globals_blake3 {
            return Err(CatalogError::Storage(format!(
                "checkpoint globals blake3 mismatch at '{}'",
                ckpt.prefix
            )));
        }
        let globals_raw = gunzip_limited(
            &globals_gz,
            DEFAULT_MAX_SNAPSHOT_BYTES,
            "checkpoint globals",
        )?;
        let mut cumulative_bytes = globals_raw.len();
        let globals_str = String::from_utf8(globals_raw)
            .map_err(|e| CatalogError::Io(format!("invalid UTF-8 in checkpoint globals: {e}")))?;
        for line in globals_str.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match serde_json::from_str::<GlobalLine>(line)? {
                GlobalLine::Collection { id, crdt } => {
                    state.collections.insert(id, *crdt);
                }
                GlobalLine::LocationDef { id, crdt } => {
                    state.locations.insert(id, *crdt);
                }
                GlobalLine::Alias { from_id, reg } => {
                    state.aliases.insert(AssetKey(from_id), reg);
                }
                GlobalLine::LinkSuggestion { id, crdt } => {
                    state.link_suggestions.insert(id, *crdt);
                }
                GlobalLine::WorkspaceDoc { key, crdt } => {
                    state.workspace_docs.insert(key, *crdt);
                }
                GlobalLine::Ext { ext } => {
                    ext.apply_to(&mut state);
                }
            }
        }

        let mut complete = true;
        for (shard_hex, expected_hash) in &manifest.shards {
            if !is_valid_shard_hex(shard_hex) {
                return Err(CatalogError::Storage(format!(
                    "invalid checkpoint shard name '{shard_hex}' at '{}'",
                    ckpt.prefix
                )));
            }
            let Some(shard_gz) = read_endpoint_bytes(
                src,
                &RelPath::parse(&format!("{}/shard_{shard_hex}.ndjson.gz", ckpt.prefix))?,
                "checkpoint shard",
                DEFAULT_MAX_SNAPSHOT_BYTES,
            )?
            else {
                complete = false;
                break;
            };
            if blake3_hex(&shard_gz) != *expected_hash {
                return Err(CatalogError::Storage(format!(
                    "checkpoint shard '{shard_hex}' blake3 mismatch at '{}'",
                    ckpt.prefix
                )));
            }
            let remaining = DEFAULT_MAX_SNAPSHOT_BYTES.saturating_sub(cumulative_bytes);
            if remaining == 0 {
                return Err(CatalogError::Storage(format!(
                    "checkpoint total decompressed size exceeds {} bytes",
                    DEFAULT_MAX_SNAPSHOT_BYTES
                )));
            }
            let shard_raw = gunzip_limited(&shard_gz, remaining, "checkpoint shard")?;
            cumulative_bytes = cumulative_bytes.saturating_add(shard_raw.len());
            let shard_str = String::from_utf8(shard_raw)
                .map_err(|e| CatalogError::Io(format!("invalid UTF-8 in checkpoint shard: {e}")))?;
            for line in shard_str.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let row: CheckpointAssetRow = serde_json::from_str(line)?;
                state.assets.insert(AssetKey(row.asset_id), row.crdt);
            }
        }
        if complete {
            state.validate()?;
            return Ok(Some((manifest, state)));
        }
    }
    Ok(None)
}

fn write_checkpoint(
    dest: &dyn DestEndpoint,
    state: &CatalogState,
    actor: &ActorId,
    ts_ms: i64,
    covered_seq: BTreeMap<ActorId, u64>,
) -> Result<(String, usize)> {
    let prefix = format!("{STORE_CKPT_DIR}/{actor}/{ts_ms}");
    let mut covered_watermarks = state.covered_watermarks.clone();
    for (act, wm) in &state.actor_watermarks {
        if covered_seq.get(act).copied().unwrap_or(0) > 0 {
            match covered_watermarks.get_mut(act) {
                Some(cur) if wm > cur => *cur = wm.clone(),
                Some(_) => {}
                None => {
                    covered_watermarks.insert(act.clone(), wm.clone());
                }
            }
        }
    }
    let mut ckpt_state = state.clone();
    ckpt_state.compact_covered_watermarks(&covered_watermarks);

    let mut g_lines = Vec::with_capacity(
        ckpt_state.collections.len()
            + ckpt_state.locations.len()
            + ckpt_state.workspace_docs.len()
            + ckpt_state.aliases.len()
            + ckpt_state.link_suggestions.len()
            + 1,
    );
    for (id, crdt) in &ckpt_state.collections {
        g_lines.push(serde_json::to_string(&GlobalLine::Collection {
            id: id.clone(),
            crdt: Box::new(crdt.clone()),
        })?);
    }
    for (id, crdt) in &ckpt_state.locations {
        g_lines.push(serde_json::to_string(&GlobalLine::LocationDef {
            id: id.clone(),
            crdt: Box::new(crdt.clone()),
        })?);
    }
    for (key, crdt) in &ckpt_state.workspace_docs {
        g_lines.push(serde_json::to_string(&GlobalLine::WorkspaceDoc {
            key: key.clone(),
            crdt: Box::new(crdt.clone()),
        })?);
    }
    for (k, reg) in &ckpt_state.aliases {
        g_lines.push(serde_json::to_string(&GlobalLine::Alias {
            from_id: k.as_asset_id(),
            reg: reg.clone(),
        })?);
    }
    for (id, crdt) in &ckpt_state.link_suggestions {
        g_lines.push(serde_json::to_string(&GlobalLine::LinkSuggestion {
            id: id.clone(),
            crdt: Box::new(crdt.clone()),
        })?);
    }
    g_lines.push(serde_json::to_string(&GlobalLine::Ext {
        ext: Box::new(CatalogStateExt::from_state(&ckpt_state)),
    })?);
    let globals_gz = gzip_bytes(format!("{}\n", g_lines.join("\n")).as_bytes())?;
    let globals_blake3 = blake3_hex(&globals_gz);
    write_endpoint_bytes(
        dest,
        &RelPath::parse(&format!("{prefix}/{CKPT_GLOBALS_FILE}"))?,
        &globals_gz,
        CollisionPolicy::SkipIfSameHash,
    )?;

    let mut sharded: [Vec<String>; 256] = std::array::from_fn(|_| Vec::new());
    for (key, ac) in &ckpt_state.assets {
        let aid = key.as_asset_id();
        sharded[usize::from(aid.0.as_bytes()[0])].push(serde_json::to_string(
            &CheckpointAssetRow {
                asset_id: aid,
                crdt: ac.clone(),
            },
        )?);
    }
    let mut shards = BTreeMap::new();
    for (idx, lines) in sharded.iter().enumerate() {
        if lines.is_empty() {
            continue;
        }
        let hex = format!("{idx:02x}");
        let gz = gzip_bytes(format!("{}\n", lines.join("\n")).as_bytes())?;
        let hash = blake3_hex(&gz);
        write_endpoint_bytes(
            dest,
            &RelPath::parse(&format!("{prefix}/shard_{hex}.ndjson.gz"))?,
            &gz,
            CollisionPolicy::SkipIfSameHash,
        )?;
        shards.insert(hex, hash);
    }
    let manifest = CheckpointManifest {
        schema: STORE_REMOTE_SCHEMA,
        catalog_id: ckpt_state.catalog_id.clone(),
        actor_id: actor.clone(),
        created_at_ms: ts_ms,
        covered_seq,
        covered_watermarks: ckpt_state.actor_watermarks.clone(),
        globals_blake3,
        shards,
    };
    let written = manifest.shards.len();
    write_endpoint_bytes(
        dest,
        &RelPath::parse(&format!("{prefix}/{CKPT_MANIFEST_FILE}"))?,
        &serde_json::to_vec_pretty(&manifest)?,
        CollisionPolicy::Overwrite,
    )?;
    Ok((prefix, written))
}

fn ensure_root_manifest(
    dest: &dyn DestEndpoint,
    scan: &RemoteScan,
    catalog_id: &str,
) -> Result<()> {
    if scan.has_root_manifest {
        return Ok(());
    }
    let bytes = serde_json::to_vec_pretty(&StoreRemoteManifest {
        schema: STORE_REMOTE_SCHEMA,
        catalog_id: catalog_id.to_owned(),
    })?;
    write_endpoint_bytes(
        dest,
        &RelPath::parse(STORE_MANIFEST_NAME)?,
        &bytes,
        CollisionPolicy::Overwrite,
    )
}

pub fn push_to_remote(
    lib: &LibraryStore,
    remote: &RepoRemote,
    cfg: &MudroomConfig,
) -> Result<RemoteSyncReport> {
    if remote.role == RepoRole::ReadOnlyMirror {
        return Err(CatalogError::invalid_field(
            "remote.role",
            format!("refusing to push to read-only mirror '{}'", remote.name),
        ));
    }
    let ep = EndpointUri::parse(&remote.redacted_uri)?;
    let source = open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
    let dest = open_dest_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
    let mut scan = scan_remote(source.as_ref())?;
    let ckpt_manifest = fetch_latest_ckpt_manifest(source.as_ref(), &scan)?.map(|(_, m)| m);
    let local_actor = lib.actor_id()?;
    let is_slice = lib.split_parent_library_id()?.is_some();
    let local_seqs = lib.applied_contiguous_seqs()?;

    if let Some(remote_actor_ops) = scan.ops.get(&local_actor) {
        for (seq, rf) in remote_actor_ops {
            match lib.lookup_applied_op_hash(&local_actor, *seq)? {
                Some(ref h) if h == &rf.hash => {}
                other => {
                    return Err(CatalogError::Conflict(format!(
                        "duplicate actor_id '{local_actor}' conflict at seq {seq}: local {other:?} vs remote {}",
                        rf.hash
                    )));
                }
            }
        }
    }
    if let Some(ref m) = ckpt_manifest
        && let Some(&rem_cov) = m.covered_seq.get(&local_actor)
        && rem_cov > local_seqs.get(&local_actor).copied().unwrap_or(0)
    {
        return Err(CatalogError::Conflict(format!(
            "duplicate actor_id '{local_actor}' conflict: remote checkpoint covers seq {rem_cov}, local has {}",
            local_seqs.get(&local_actor).copied().unwrap_or(0)
        )));
    }

    let (mut pushed_batches, mut pushed_events) = (0usize, 0usize);
    let unflushed = if is_slice {
        lib.catalog_store()
            .unflushed_events_for_actor(&local_actor)?
    } else {
        lib.catalog_store().unflushed_events()?
    };
    if !unflushed.is_empty() {
        let raw = encode_events_ndjson(&unflushed)?;
        if raw.len() > DEFAULT_MAX_NDJSON_BYTES {
            return Err(CatalogError::Storage(format!(
                "encoded op-file batch ({} bytes) exceeds limit ({} bytes)",
                raw.len(),
                DEFAULT_MAX_NDJSON_BYTES
            )));
        }
        let gz = gzip_bytes(raw.as_bytes())?;
        let hash = blake3_32(&gz);
        let seq = lib.peek_next_local_op_seq(&local_actor)?;
        if let Some(rf) = scan.ops.get(&local_actor).and_then(|m| m.get(&seq))
            && rf.hash != hash
        {
            return Err(CatalogError::Conflict(format!(
                "duplicate actor_id '{local_actor}' conflict at seq {seq}: {hash} vs {}",
                rf.hash
            )));
        }
        let key = format!("{STORE_OPS_DIR}/{local_actor}/{seq:012}-{hash}.ndjson.gz");
        let rel = RelPath::parse(&key)?;
        write_endpoint_bytes(dest.as_ref(), &rel, &gz, CollisionPolicy::SkipIfSameHash)?;
        lib.commit_pushed_op_file(&local_actor, seq, &hash, &gz, &unflushed)?;
        if !scan
            .ops
            .get(&local_actor)
            .is_some_and(|m| m.contains_key(&seq))
        {
            pushed_batches += 1;
            pushed_events += unflushed.len();
        }
        scan.ops.entry(local_actor.clone()).or_default().insert(
            seq,
            RemoteOpFile {
                key,
                hash,
                mtime_ns: None,
            },
        );
    }

    for (actor, seq, hash, gz) in lib.list_cached_op_files()? {
        if is_slice && actor != local_actor {
            continue;
        }
        if ckpt_manifest
            .as_ref()
            .and_then(|m| m.covered_seq.get(&actor))
            .is_some_and(|&cov| seq <= cov)
        {
            continue;
        }
        if let Some(rf) = scan.ops.get(&actor).and_then(|m| m.get(&seq)) {
            if rf.hash != hash {
                return Err(CatalogError::Conflict(format!(
                    "duplicate op-file conflict pushing ({actor}, seq {seq}): {hash} vs {}",
                    rf.hash
                )));
            }
            continue;
        }
        let key = format!("{STORE_OPS_DIR}/{actor}/{seq:012}-{hash}.ndjson.gz");
        let rel = RelPath::parse(&key)?;
        let n_evs = decode_op_gz(&gz)?.len();
        write_endpoint_bytes(dest.as_ref(), &rel, &gz, CollisionPolicy::SkipIfSameHash)?;
        pushed_batches += 1;
        pushed_events += n_evs;
        scan.ops.entry(actor).or_default().insert(
            seq,
            RemoteOpFile {
                key,
                hash,
                mtime_ns: None,
            },
        );
    }

    let mut remote_seqs = contiguous_remote_seqs(&scan, ckpt_manifest.as_ref());
    let updated_local_seqs = lib.applied_contiguous_seqs()?;
    if !is_slice {
        let missing_remote_history = updated_local_seqs
            .iter()
            .any(|(a, &loc_cov)| loc_cov > 0 && remote_seqs.get(a).copied().unwrap_or(0) < loc_cov);
        let empty_remote_with_state = scan.ops.is_empty() && scan.ckpts.is_empty();
        if missing_remote_history || empty_remote_with_state {
            if let Some(ref m) = ckpt_manifest {
                for (rem_actor, &rem_cov) in &m.covered_seq {
                    let loc_cov = updated_local_seqs.get(rem_actor).copied().unwrap_or(0);
                    if rem_cov > loc_cov {
                        return Err(CatalogError::Conflict(format!(
                            "local store is behind remote '{}' checkpoint for actor '{rem_actor}' ({loc_cov} < {rem_cov}); pull before pushing checkpoint",
                            remote.name
                        )));
                    }
                }
            }
            let state = lib.load_state()?;
            let has_state = !state.assets.is_empty()
                || !state.collections.is_empty()
                || !state.locations.is_empty()
                || !state.workspace_docs.is_empty()
                || !state.people.is_empty()
                || !state.aliases.is_empty()
                || !state.link_suggestions.is_empty()
                || !state.batches.is_empty()
                || !state.cluster_bindings.is_empty()
                || !state.cluster_hidden.is_empty()
                || !state.publish_records.is_empty()
                || !state.publish_retracts.is_empty();
            if has_state || missing_remote_history {
                let ts_ms = next_ckpt_ts_ms(&scan);
                write_checkpoint(
                    dest.as_ref(),
                    &state,
                    &local_actor,
                    ts_ms,
                    updated_local_seqs.clone(),
                )?;
                for (a, cov) in updated_local_seqs {
                    let entry = remote_seqs.entry(a).or_insert(0);
                    if cov > *entry {
                        *entry = cov;
                    }
                }
            }
        }
    }

    let catalog_id = lib.catalog_id()?;
    ensure_root_manifest(dest.as_ref(), &scan, &catalog_id)?;
    lib.update_remote_sync_state(&remote.name, &remote_seqs, now_unix_ms())?;
    let local_assets = lib.catalog_store().active_asset_count()?;
    let final_local_seqs = lib.applied_contiguous_seqs()?;
    let has_remote_unpulled = checkpoint_needed(&final_local_seqs, &scan, ckpt_manifest.as_ref())
        || scan.ops.iter().any(|(a, m)| {
            let have = final_local_seqs.get(a).copied().unwrap_or(0);
            m.keys().any(|&s| s > have)
        });
    Ok(RemoteSyncReport {
        remote_name: remote.name.clone(),
        redacted_uri: redact_uri_credentials(&remote.redacted_uri),
        catalog_id,
        pushed_batches,
        pushed_events,
        pulled_batches: 0,
        pulled_events: 0,
        checkpoint_applied: false,
        local_assets,
        converged: !has_remote_unpulled,
    })
}

pub fn pull_from_remote(
    lib: &LibraryStore,
    remote: &RepoRemote,
    cfg: &MudroomConfig,
    fresh_clone: bool,
) -> Result<RemoteSyncReport> {
    pull_from_remote_inner(lib, remote, cfg, fresh_clone, false)
}

fn pull_from_remote_inner(
    lib: &LibraryStore,
    remote: &RepoRemote,
    cfg: &MudroomConfig,
    fresh_clone: bool,
    is_new_clone: bool,
) -> Result<RemoteSyncReport> {
    let ep = EndpointUri::parse(&remote.redacted_uri)?;
    if ep.scheme() == EndpointScheme::File {
        let p = PathBuf::from(ep.file_path_str()?);
        if !p.exists() {
            return Err(CatalogError::NotFound(format!(
                "remote path does not exist: {}",
                p.display()
            )));
        }
    }
    let source = open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
    let scan = scan_remote(source.as_ref())?;
    let ckpt_manifest = fetch_latest_ckpt_manifest(source.as_ref(), &scan)?.map(|(_, m)| m);
    let local_actor = lib.actor_id()?;
    let is_slice = lib.split_parent_library_id()?.is_some();

    for (actor, seq_map) in &scan.ops {
        for (seq, rf) in seq_map {
            if let Some(local_hash) = lib.lookup_applied_op_hash(actor, *seq)? {
                if local_hash != rf.hash {
                    return Err(CatalogError::Conflict(format!(
                        "op-file hash mismatch for ({actor}, seq {seq}): {local_hash} vs {}",
                        rf.hash
                    )));
                }
            } else if !is_new_clone && actor == &local_actor {
                return Err(CatalogError::Conflict(format!(
                    "duplicate actor_id '{local_actor}' conflict at remote seq {seq} (not emitted by this store)"
                )));
            }
        }
    }

    let mut local_seqs = if fresh_clone {
        BTreeMap::new()
    } else {
        lib.applied_contiguous_seqs()?
    };
    if !is_new_clone
        && let Some(ref m) = ckpt_manifest
        && let Some(&rem_cov) = m.covered_seq.get(&local_actor)
        && rem_cov
            > lib
                .applied_contiguous_seqs()?
                .get(&local_actor)
                .copied()
                .unwrap_or(0)
    {
        return Err(CatalogError::Conflict(format!(
            "duplicate actor_id '{local_actor}' conflict: remote checkpoint covers seq {rem_cov} not applied locally"
        )));
    }
    let need_ckpt = fresh_clone || checkpoint_needed(&local_seqs, &scan, ckpt_manifest.as_ref());

    let mut checkpoint_applied = false;
    let mut preserved_unflushed: Vec<CatalogEvent> = Vec::new();
    if need_ckpt
        && let Some((manifest, ckpt_state)) = fetch_latest_checkpoint(source.as_ref(), &scan)?
    {
        if fresh_clone {
            preserved_unflushed = lib
                .catalog_store()
                .reset_for_rebuild_preserving_unflushed(&ckpt_state)?;
        } else {
            lib.catalog_store().merge_checkpoint_state(&ckpt_state)?;
        }
        lib.record_checkpoint_covered_seqs(&manifest.covered_seq)?;
        for (actor, cov) in manifest.covered_seq {
            let cur = local_seqs.entry(actor).or_insert(0);
            if cov > *cur {
                *cur = cov;
            }
        }
        checkpoint_applied = true;
    } else if fresh_clone {
        let empty = CatalogState::new(&lib.catalog_id()?)?;
        preserved_unflushed = lib
            .catalog_store()
            .reset_for_rebuild_preserving_unflushed(&empty)?;
    }

    let (mut pulled_batches, mut pulled_events) = (0usize, 0usize);
    for (actor, seq_map) in &scan.ops {
        let mut expected = local_seqs.get(actor).copied().unwrap_or(0) + 1;
        for (&seq, rf) in seq_map {
            if seq < expected {
                if is_new_clone && actor == &local_actor {
                    lib.record_applied_op_file(actor, seq, &rf.hash, None)?;
                }
                continue;
            }
            if seq > expected {
                return Err(CatalogError::Storage(format!(
                    "missing op-file gap on remote '{}' for actor '{actor}' at seq {expected} (next {seq})",
                    remote.name
                )));
            }
            let (gz, events) = fetch_and_verify_op(source.as_ref(), rf)?;
            pulled_events += lib
                .catalog_store()
                .apply_pulled_events_with_seq(&events, seq)?;
            lib.record_applied_op_file(actor, seq, &rf.hash, Some(&gz))?;
            pulled_batches += 1;
            expected += 1;
        }
    }
    if fresh_clone && !preserved_unflushed.is_empty() {
        lib.catalog_store()
            .apply_unflushed_materialized(&preserved_unflushed)?;
    }

    let remote_seqs = contiguous_remote_seqs(&scan, ckpt_manifest.as_ref());
    lib.update_remote_sync_state(&remote.name, &remote_seqs, now_unix_ms())?;
    let catalog_id = lib.catalog_id()?;
    let local_assets = lib.catalog_store().active_asset_count()?;
    let unflushed = if is_slice {
        lib.catalog_store()
            .unflushed_events_for_actor(&local_actor)?
            .len()
    } else {
        lib.catalog_store().unflushed_events()?.len()
    };
    let has_unpushed_cached = lib.list_cached_op_files()?.into_iter().any(|(a, s, _, _)| {
        if is_slice && a != local_actor {
            return false;
        }
        let covered_by_ckpt = ckpt_manifest
            .as_ref()
            .and_then(|m| m.covered_seq.get(&a))
            .is_some_and(|&cov| s <= cov);
        !covered_by_ckpt && !scan.ops.get(&a).is_some_and(|m| m.contains_key(&s))
    });
    Ok(RemoteSyncReport {
        remote_name: remote.name.clone(),
        redacted_uri: redact_uri_credentials(&remote.redacted_uri),
        catalog_id,
        pushed_batches: 0,
        pushed_events: 0,
        pulled_batches,
        pulled_events,
        checkpoint_applied,
        local_assets,
        converged: unflushed == 0 && !has_unpushed_cached,
    })
}

pub fn sync_with_remote(
    lib: &LibraryStore,
    remote: &RepoRemote,
    cfg: &MudroomConfig,
) -> Result<RemoteSyncReport> {
    let pull_rep = pull_from_remote(lib, remote, cfg, false)?;
    if remote.role == RepoRole::ReadOnlyMirror {
        return Ok(pull_rep);
    }
    let push_rep = push_to_remote(lib, remote, cfg)?;
    Ok(RemoteSyncReport {
        pulled_batches: pull_rep.pulled_batches,
        pulled_events: pull_rep.pulled_events,
        checkpoint_applied: pull_rep.checkpoint_applied,
        ..push_rep
    })
}

pub fn clone_from_remote(
    uri: &str,
    dest_path: impl AsRef<Path>,
    mut opts: LibraryInitOptions,
    remote_name: &str,
    cfg: &MudroomConfig,
) -> Result<(LibraryStore, RemoteSyncReport)> {
    let ep = EndpointUri::parse(uri)?;
    let source = open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
    if opts.catalog_id.is_none()
        && let Some(raw) = read_endpoint_bytes(
            source.as_ref(),
            &RelPath::parse(STORE_MANIFEST_NAME)?,
            "manifest",
            65_536,
        )?
    {
        let m: StoreRemoteManifest = serde_json::from_slice(&raw)?;
        if m.schema != STORE_REMOTE_SCHEMA {
            return Err(CatalogError::Storage(format!(
                "unsupported remote manifest schema {} (expected {})",
                m.schema, STORE_REMOTE_SCHEMA
            )));
        }
        opts.catalog_id = Some(m.catalog_id);
    }
    let lib = LibraryStore::init(dest_path, opts)?;
    let remote = RepoRemote {
        name: remote_name.to_owned(),
        catalog_id: lib.catalog_id()?,
        kind: mudroom_core::RepoBackendKind::TransportBundle,
        redacted_uri: redact_uri_credentials(uri),
        auth_env: None,
        role: RepoRole::ReadWriteMirror,
        auto_sync: true,
        priority: 10,
    };
    lib.upsert_repo_remote(&remote)?;
    let rep = pull_from_remote_inner(&lib, &remote, cfg, true, true)?;
    Ok((lib, rep))
}

pub fn gc_store(
    lib: &LibraryStore,
    remote: Option<&RepoRemote>,
    prune_grace_ms: i64,
    cfg: &MudroomConfig,
) -> Result<StoreGcReport> {
    let state = lib.load_state()?;
    let actor = lib.actor_id()?;
    let now_ms = now_unix_ms();
    let covered_seq = lib.applied_contiguous_seqs()?;
    let (mut checkpoint_prefix, mut shards_written, mut remote_ops_pruned) = (None, 0usize, 0usize);

    if let Some(rem) = remote {
        if rem.role == RepoRole::ReadOnlyMirror {
            return Err(CatalogError::invalid_field(
                "remote.role",
                format!("refusing to gc read-only mirror '{}'", rem.name),
            ));
        }
        let ep = EndpointUri::parse(&rem.redacted_uri)?;
        let source = open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
        let dest = open_dest_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
        let scan = scan_remote(source.as_ref())?;
        if let Some((_, ckpt_manifest)) = fetch_latest_ckpt_manifest(source.as_ref(), &scan)? {
            for (rem_actor, &rem_cov) in &ckpt_manifest.covered_seq {
                let loc_cov = covered_seq.get(rem_actor).copied().unwrap_or(0);
                if rem_cov > loc_cov {
                    return Err(CatalogError::Conflict(format!(
                        "local store is behind remote '{}' checkpoint for actor '{rem_actor}' ({loc_cov} < {rem_cov}); pull before running gc",
                        rem.name
                    )));
                }
            }
        }
        for (op_actor, seq_map) in &scan.ops {
            let max_cov = covered_seq.get(op_actor).copied().unwrap_or(0);
            for (&seq, rf) in seq_map {
                if seq > max_cov {
                    continue;
                }
                if let Some(local_hash) = lib.lookup_applied_op_hash(op_actor, seq)?
                    && local_hash != rf.hash
                {
                    return Err(CatalogError::Conflict(format!(
                        "op-file hash mismatch on remote '{}' for ({op_actor}, seq {seq}): {local_hash} vs {}",
                        rem.name, rf.hash
                    )));
                }
            }
        }
        let ts_ms = next_ckpt_ts_ms(&scan);
        let (prefix, written) =
            write_checkpoint(dest.as_ref(), &state, &actor, ts_ms, covered_seq.clone())?;
        ensure_root_manifest(dest.as_ref(), &scan, &state.catalog_id)?;
        lib.update_remote_sync_state(&rem.name, &covered_seq, ts_ms)?;
        checkpoint_prefix = Some(prefix);
        shards_written = written;

        for (op_actor, seq_map) in &scan.ops {
            let max_cov = covered_seq.get(op_actor).copied().unwrap_or(0);
            for (&seq, rf) in seq_map {
                if seq > max_cov {
                    continue;
                }
                let past_grace = prune_grace_ms <= 0
                    || rf
                        .mtime_ns
                        .is_some_and(|ns| now_ms.saturating_sub(ns / 1_000_000) >= prune_grace_ms);
                if past_grace {
                    source.remove(&RelPath::parse(&rf.key)?)?;
                    remote_ops_pruned += 1;
                }
            }
        }
    }

    let safe_seqs = lib.min_confirmed_remote_seqs()?.unwrap_or_default();
    let local_events_pruned = lib.catalog_store().prune_flushed_events()?;
    let local_cache_pruned = lib.prune_cached_op_bytes_up_to(&safe_seqs)?;
    Ok(StoreGcReport {
        remote_name: remote.map(|r| r.name.clone()),
        checkpoint_prefix,
        shards_written,
        assets_checkpointed: state.assets.len(),
        remote_ops_pruned,
        local_events_pruned,
        local_cache_pruned,
    })
}

pub fn remote_sync_status_opfile(
    lib: &LibraryStore,
    remote: &RepoRemote,
    last_synced_ms: Option<i64>,
    cfg: &MudroomConfig,
) -> Result<RepoSyncStatus> {
    let ep = EndpointUri::parse(&remote.redacted_uri)?;
    if ep.scheme() == EndpointScheme::File {
        let p = PathBuf::from(ep.file_path_str()?);
        if !p.exists() {
            return Err(CatalogError::NotFound(format!(
                "remote path does not exist: {}",
                p.display()
            )));
        }
    }
    let source = open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
    let scan = scan_remote(source.as_ref())?;
    let ckpt_manifest = fetch_latest_ckpt_manifest(source.as_ref(), &scan)?.map(|(_, m)| m);
    let local_seqs = lib.applied_contiguous_seqs()?;
    let local_actor = lib.actor_id()?;
    let is_slice = lib.split_parent_library_id()?.is_some();
    let unflushed = if is_slice {
        lib.catalog_store()
            .unflushed_events_for_actor(&local_actor)?
            .len()
    } else {
        lib.catalog_store().unflushed_events()?.len()
    };

    let mut ahead_events = usize::from(unflushed > 0);
    for (actor, seq, _, _) in lib.list_cached_op_files()? {
        if is_slice && actor != local_actor {
            continue;
        }
        let covered_by_ckpt = ckpt_manifest
            .as_ref()
            .and_then(|m| m.covered_seq.get(&actor))
            .is_some_and(|&cov| seq <= cov);
        if !covered_by_ckpt && !scan.ops.get(&actor).is_some_and(|m| m.contains_key(&seq)) {
            ahead_events += 1;
        }
    }
    let mut behind_events: usize = scan
        .ops
        .iter()
        .map(|(a, m)| {
            let have = local_seqs.get(a).copied().unwrap_or(0);
            m.keys().filter(|&&s| s > have).count()
        })
        .sum();
    if let Some(ref m) = ckpt_manifest {
        let missing_ckpt_actor = m.covered_seq.iter().any(|(a, &cov)| {
            let have = local_seqs.get(a).copied().unwrap_or(0);
            cov > have
                && !scan
                    .ops
                    .get(a)
                    .is_some_and(|ops| (have + 1..=cov).all(|s| ops.contains_key(&s)))
        });
        if missing_ckpt_actor
            || (behind_events == 0 && m.covered_seq.is_empty() && scan.ops.is_empty())
        {
            behind_events = behind_events.max(1);
        }
    } else if behind_events == 0
        && !scan.ckpts.is_empty()
        && lib.catalog_store().active_asset_count()? == 0
    {
        behind_events = 1;
    }

    let health = match (ahead_events, behind_events) {
        (0, 0) => SyncHealth::Synced,
        (_, 0) => SyncHealth::Ahead,
        (0, _) => SyncHealth::Behind,
        (_, _) => SyncHealth::Diverged,
    };
    Ok(RepoSyncStatus {
        remote_name: remote.name.clone(),
        redacted_uri: remote.redacted_uri.clone(),
        role: remote.role,
        auto_sync: remote.auto_sync,
        ahead_events,
        behind_events,
        health,
        last_synced_ms,
        error: None,
    })
}

pub fn load_remote_store_state(
    uri: &str,
    catalog_id: &str,
    cfg: &MudroomConfig,
) -> Result<CatalogState> {
    let trimmed = uri.trim();
    if !trimmed.contains("://") {
        let p = Path::new(trimmed);
        if p.extension().is_some_and(|e| e == "sqlite" || e == "db") {
            return crate::store::SqliteCatalogStore::open_readonly(p)?.load_state();
        }
    }
    let ep = EndpointUri::parse(trimmed)?;
    if ep.scheme() == EndpointScheme::File {
        let p = PathBuf::from(ep.file_path_str()?);
        if p.extension().is_some_and(|e| e == "sqlite" || e == "db") {
            return crate::store::SqliteCatalogStore::open_readonly(&p)?.load_state();
        }
        if !p.exists() {
            return Err(CatalogError::NotFound(format!(
                "remote path does not exist: {}",
                p.display()
            )));
        }
    }
    let source = open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)?;
    let scan = scan_remote(source.as_ref())?;
    let mut covered_seq = BTreeMap::new();
    let mut state =
        if let Some((manifest, ckpt_state)) = fetch_latest_checkpoint(source.as_ref(), &scan)? {
            covered_seq = manifest.covered_seq;
            ckpt_state
        } else {
            CatalogState::new(catalog_id)?
        };
    for (actor, seq_map) in &scan.ops {
        let mut expected = covered_seq.get(actor).copied().unwrap_or(0) + 1;
        for (&seq, rf) in seq_map {
            if seq < expected {
                continue;
            }
            if seq > expected {
                return Err(CatalogError::Storage(format!(
                    "missing op-file gap on remote for actor '{actor}' at seq {expected} (next {seq})"
                )));
            }
            let (_, events) = fetch_and_verify_op(source.as_ref(), rf)?;
            state.apply_events(&events)?;
            expected += 1;
        }
    }
    Ok(state)
}
