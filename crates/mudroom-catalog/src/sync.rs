//! Option D append-only gzipped NDJSON op-file & 256-shard checkpoint sync engine over `mudroom-io`.

use std::{
    collections::BTreeMap,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use mudroom_core::{
    AssetId, CollisionPolicy, EndpointScheme, EndpointUri, MudroomConfig, RelPath, RepoRemote,
    RepoRole, RepoSyncStatus, SyncHealth, TransferError, redact_uri_credentials,
};
use mudroom_io::{
    DestEndpoint, HttpConfig, ListingResult, SourceEndpoint, open_dest_with, open_source_with,
};
use serde::{Deserialize, Serialize};

use crate::{
    common::now_unix_ms,
    crdt::{
        AssetCrdt, CatalogEvent, CatalogState, CollectionCrdt, DEFAULT_MAX_NDJSON_BYTES,
        DEFAULT_MAX_SNAPSHOT_BYTES, HlcTimestamp, LinkSuggestionCrdt, LwwRegister,
        decode_events_ndjson, encode_events_ndjson,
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
    Alias {
        from_id: AssetId,
        reg: LwwRegister<AssetAlias>,
    },
    LinkSuggestion {
        id: String,
        crdt: Box<LinkSuggestionCrdt>,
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
        let mut state = CatalogState::new(&manifest.catalog_id)?;
        state.actor_watermarks = manifest.covered_watermarks.clone();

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
        let globals_str = String::from_utf8(gunzip_limited(
            &globals_gz,
            DEFAULT_MAX_SNAPSHOT_BYTES,
            "checkpoint globals",
        )?)
        .map_err(|e| CatalogError::Io(format!("invalid UTF-8 in checkpoint globals: {e}")))?;
        for line in globals_str.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match serde_json::from_str::<GlobalLine>(line)? {
                GlobalLine::Collection { id, crdt } => {
                    state.collections.insert(id, *crdt);
                }
                GlobalLine::Alias { from_id, reg } => {
                    state.aliases.insert(AssetKey(from_id), reg);
                }
                GlobalLine::LinkSuggestion { id, crdt } => {
                    state.link_suggestions.insert(id, *crdt);
                }
                GlobalLine::Ext { ext } => {
                    ext.apply_to(&mut state);
                }
            }
        }

        let mut complete = true;
        for (shard_hex, expected_hash) in &manifest.shards {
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
            let shard_str = String::from_utf8(gunzip_limited(
                &shard_gz,
                DEFAULT_MAX_SNAPSHOT_BYTES,
                "checkpoint shard",
            )?)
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
    let mut g_lines = Vec::with_capacity(
        state.collections.len() + state.aliases.len() + state.link_suggestions.len() + 1,
    );
    for (id, crdt) in &state.collections {
        g_lines.push(serde_json::to_string(&GlobalLine::Collection {
            id: id.clone(),
            crdt: Box::new(crdt.clone()),
        })?);
    }
    for (k, reg) in &state.aliases {
        g_lines.push(serde_json::to_string(&GlobalLine::Alias {
            from_id: k.as_asset_id(),
            reg: reg.clone(),
        })?);
    }
    for (id, crdt) in &state.link_suggestions {
        g_lines.push(serde_json::to_string(&GlobalLine::LinkSuggestion {
            id: id.clone(),
            crdt: Box::new(crdt.clone()),
        })?);
    }
    g_lines.push(serde_json::to_string(&GlobalLine::Ext {
        ext: Box::new(CatalogStateExt::from_state(state)),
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
    for (key, ac) in &state.assets {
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
        catalog_id: state.catalog_id.clone(),
        actor_id: actor.clone(),
        created_at_ms: ts_ms,
        covered_seq,
        covered_watermarks: state.actor_watermarks.clone(),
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
    let scan = scan_remote(source.as_ref())?;
    let local_actor = lib.actor_id()?;
    let is_slice = lib.split_parent_library_id()?.is_some();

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

    let unflushed = lib
        .catalog_store()
        .unflushed_events_for_actor(&local_actor)?;
    if !unflushed.is_empty() {
        let seq = lib.next_local_op_seq(&local_actor)?;
        let raw = encode_events_ndjson(&unflushed)?;
        let gz = gzip_bytes(raw.as_bytes())?;
        let hash = blake3_32(&gz);
        lib.record_applied_op_file(&local_actor, seq, &hash, Some(&gz))?;
        lib.catalog_store().mark_events_flushed(&unflushed, seq)?;
    }

    let (mut pushed_batches, mut pushed_events) = (0usize, 0usize);
    let mut remote_seqs: BTreeMap<ActorId, u64> = scan
        .ops
        .iter()
        .filter_map(|(a, m)| m.keys().next_back().map(|s| (a.clone(), *s)))
        .collect();

    for (actor, seq, hash, gz) in lib.list_cached_op_files()? {
        if is_slice && actor != local_actor {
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
        let rel = RelPath::parse(&format!(
            "{STORE_OPS_DIR}/{actor}/{seq:012}-{hash}.ndjson.gz"
        ))?;
        let n_evs = decode_op_gz(&gz)?.len();
        write_endpoint_bytes(dest.as_ref(), &rel, &gz, CollisionPolicy::SkipIfSameHash)?;
        pushed_batches += 1;
        pushed_events += n_evs;
        let cur = remote_seqs.entry(actor).or_insert(0);
        if seq > *cur {
            *cur = seq;
        }
    }

    if scan.ops.is_empty() && scan.ckpts.is_empty() && pushed_batches == 0 && !is_slice {
        let state = lib.load_state()?;
        if !state.assets.is_empty() || !state.collections.is_empty() {
            write_checkpoint(
                dest.as_ref(),
                &state,
                &local_actor,
                now_unix_ms(),
                lib.applied_contiguous_seqs()?,
            )?;
        }
    }

    let catalog_id = lib.catalog_id()?;
    ensure_root_manifest(dest.as_ref(), &scan, &catalog_id)?;
    lib.update_remote_sync_state(&remote.name, &remote_seqs, now_unix_ms())?;
    let local_assets = lib.load_state()?.active_assets().len();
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
        converged: true,
    })
}

pub fn pull_from_remote(
    lib: &LibraryStore,
    remote: &RepoRemote,
    cfg: &MudroomConfig,
    fresh_clone: bool,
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

    for (actor, seq_map) in &scan.ops {
        for (seq, rf) in seq_map {
            if let Some(local_hash) = lib.lookup_applied_op_hash(actor, *seq)?
                && local_hash != rf.hash
            {
                return Err(CatalogError::Conflict(format!(
                    "op-file hash mismatch for ({actor}, seq {seq}): {local_hash} vs {}",
                    rf.hash
                )));
            }
        }
    }

    let mut local_seqs = if fresh_clone {
        BTreeMap::new()
    } else {
        lib.applied_contiguous_seqs()?
    };
    let need_ckpt = fresh_clone
        || scan.ops.iter().any(|(a, m)| {
            m.keys()
                .next()
                .is_some_and(|&s| s > local_seqs.get(a).copied().unwrap_or(0) + 1)
        })
        || (scan.ops.is_empty() && !scan.ckpts.is_empty());

    let mut checkpoint_applied = false;
    if need_ckpt
        && let Some((manifest, ckpt_state)) = fetch_latest_checkpoint(source.as_ref(), &scan)?
    {
        if fresh_clone {
            lib.catalog_store().rebuild_from_state(&ckpt_state)?;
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
        lib.catalog_store().rebuild_from_state(&empty)?;
    }

    let (mut pulled_batches, mut pulled_events) = (0usize, 0usize);
    let mut remote_seqs = BTreeMap::new();
    for (actor, seq_map) in &scan.ops {
        let mut expected = local_seqs.get(actor).copied().unwrap_or(0) + 1;
        for (&seq, rf) in seq_map {
            if seq < expected {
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
        if let Some(&max_seq) = seq_map.keys().next_back() {
            remote_seqs.insert(actor.clone(), max_seq);
        }
    }

    lib.update_remote_sync_state(&remote.name, &remote_seqs, now_unix_ms())?;
    let state_after = lib.load_state()?;
    let unflushed = lib
        .catalog_store()
        .unflushed_events_for_actor(&lib.actor_id()?)?
        .len();
    Ok(RemoteSyncReport {
        remote_name: remote.name.clone(),
        redacted_uri: redact_uri_credentials(&remote.redacted_uri),
        catalog_id: state_after.catalog_id.clone(),
        pushed_batches: 0,
        pushed_events: 0,
        pulled_batches,
        pulled_events,
        checkpoint_applied,
        local_assets: state_after.active_assets().len(),
        converged: unflushed == 0,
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
        && let Ok(m) = serde_json::from_slice::<StoreRemoteManifest>(&raw)
    {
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
    let rep = pull_from_remote(&lib, &remote, cfg, true)?;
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
        let (prefix, written) =
            write_checkpoint(dest.as_ref(), &state, &actor, now_ms, covered_seq.clone())?;
        ensure_root_manifest(dest.as_ref(), &scan, &state.catalog_id)?;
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

    let local_events_pruned = lib.catalog_store().prune_flushed_events()?;
    let local_cache_pruned = lib.prune_cached_op_bytes_up_to(&covered_seq)?;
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
    let local_seqs = lib.applied_contiguous_seqs()?;
    let local_actor = lib.actor_id()?;
    let unflushed = lib
        .catalog_store()
        .unflushed_events_for_actor(&local_actor)?
        .len();
    let is_slice = lib.split_parent_library_id()?.is_some();

    let mut ahead_events = usize::from(unflushed > 0);
    for (actor, seq, _, _) in lib.list_cached_op_files()? {
        if is_slice && actor != local_actor {
            continue;
        }
        if !scan.ops.get(&actor).is_some_and(|m| m.contains_key(&seq)) {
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
    if behind_events == 0 && !scan.ckpts.is_empty() && lib.load_state()?.assets.is_empty() {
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
        let cov = covered_seq.get(actor).copied().unwrap_or(0);
        for (&seq, rf) in seq_map {
            if seq <= cov {
                continue;
            }
            let (_, events) = fetch_and_verify_op(source.as_ref(), rf)?;
            state.apply_events(&events)?;
        }
    }
    Ok(state)
}
