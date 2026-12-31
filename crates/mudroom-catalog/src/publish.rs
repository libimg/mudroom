//! View-agnostic incremental publish provenance, deterministic `blake3` fingerprinting,
//! 3-way diffing, `PublishOffline` location preflight, render preset execution, and
//! extensible `PublishDestination` adapters (`specs/catalog-view.md` §8).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use libimg_core::{MetadataPolicy, ResourceBudget};
use libimg_ops::{BorderMode, SpatialOp};
use mudroom_core::{AssetId, EndpointUri, LocationRole, RelPath};
use serde::{Deserialize, Serialize};

use crate::{
    apple_photos::{
        APPLE_PHOTOS_MANIFEST_NAME, ApplePhotosManifest, ApplePhotosManifestAlbum,
        ApplePhotosManifestAsset,
    },
    crdt::{CatalogEvent, CatalogOp, CatalogState, HlcClock},
    edit::{
        EditSelector, ExportImageFormat, apply_mudroom_edit_to_frame, decode_path_to_linear,
        encode_linear_frame, select_edit_targets,
    },
    error::{CatalogError, Result},
    model::{
        Asset, AssetKey, BatchId, PublishRecord, PublishSourceTier, PublishStatus, Variant,
        VariantId, VariantRef, sanitize_publish_uri,
    },
    store::CatalogCheckout,
    xmp::XmpSidecar,
};

/// Schema identifier for [`PublishPlan`] JSON payloads.
pub const PUBLISH_PLAN_SCHEMA: &str = "mudroom.publish_plan@v1";
/// Schema identifier for [`PublishReport`] JSON payloads.
pub const PUBLISH_REPORT_SCHEMA: &str = "mudroom.publish_report@v1";

/// Policy controlling how offline originals are handled during publish planning and execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishOffline {
    /// Skip offline assets when no readable full original exists.
    #[default]
    SkipOffline,
    /// Fall back to cached `SmartProxy2048` when all full originals are offline.
    UseProxyIfAvailable,
    /// Abort `execute_publish_plan` with zero uploads/events if any selected item is offline.
    FailIfAnyOffline,
}

/// Target adapter category recorded on [`PublishTargetConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublishTargetKind {
    /// Local filesystem directory (`file:///...`).
    LocalDir,
    /// S3 / Cloudflare R2 / compatible object storage (`s3://...`).
    S3,
    /// SSH/SFTP endpoint (`sftp://...`).
    Sftp,
    /// HTTP/WebDAV endpoint (`http://...` / `https://...` / `webdav://...`).
    WebDav,
    /// Portable Apple Photos bundle (`applephotos://...`).
    ApplePhotos,
    /// Reuses an existing named catalog/config location endpoint.
    ExistingLocation {
        /// Logical name or URI prefix of the existing location.
        endpoint_name: String,
    },
    /// Any other URI endpoint (`gdrive://`, `dropbox://`, `box://`, `onedrive://`, etc.).
    #[default]
    CustomUri,
}

impl PublishTargetKind {
    /// Infers [`PublishTargetKind`] from a destination URI string.
    pub fn infer_from_uri(uri: &str) -> Self {
        let lower = uri.to_ascii_lowercase();
        if lower.starts_with("file://") {
            Self::LocalDir
        } else if lower.starts_with("s3://") || lower.starts_with("r2://") {
            Self::S3
        } else if lower.starts_with("sftp://") {
            Self::Sftp
        } else if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("webdav://")
        {
            Self::WebDav
        } else if lower.starts_with("applephotos://") {
            Self::ApplePhotos
        } else {
            Self::CustomUri
        }
    }
}

/// Non-secret render preset configuration included in [`compute_publish_fingerprint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishRenderPreset {
    /// Target raster format.
    pub format: ExportImageFormat,
    /// Optional long-edge resize cap in pixels (`None` = native resolution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_edge_px: Option<u32>,
    /// Embedded container metadata policy (`KeepAll`, `WebSafe`, `StripAllExceptColor`, `StripAll`).
    pub metadata_policy: MetadataPolicy,
    /// Embed XMP packet in exported raster container when supported.
    pub embed_xmp: bool,
    /// Emit companion `.xmp` sidecar next to rendered output.
    pub write_sidecar_xmp: bool,
}

impl Default for PublishRenderPreset {
    fn default() -> Self {
        Self {
            format: ExportImageFormat::Jpeg { quality: 92 },
            max_edge_px: None,
            metadata_policy: MetadataPolicy::KeepAll,
            embed_xmp: true,
            write_sidecar_xmp: false,
        }
    }
}

/// Non-secret target configuration passed to [`plan_publish`] and [`execute_publish_plan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishTargetConfig {
    /// Logical target ID (credential-sanitized).
    pub target_id: String,
    /// Destination URI (`file:///...`, `applephotos://...`, `s3://...`, etc.; credential-sanitized).
    pub destination_uri: String,
    /// Target adapter kind (`LocalDir`, `S3`, `Sftp`, `WebDav`, `ApplePhotos`, `ExistingLocation`, etc.).
    #[serde(default)]
    pub target_kind: PublishTargetKind,
    /// Optional scope isolation ID (collection/tag/query) so multi-album publishes stay isolated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    /// Policy governing offline originals (`SkipOffline` | `UseProxyIfAvailable` | `FailIfAnyOffline`).
    #[serde(default)]
    pub offline_policy: PublishOffline,
    /// Mark items no longer in `scope_id` as `Removed` for retraction.
    pub retract_removed: bool,
    /// Force re-render/re-upload even when fingerprint matches.
    pub force: bool,
}

/// 3-way classification bucket produced by [`plan_publish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishDiffKind {
    /// Not previously published to `(target_id, scope_id)`.
    New,
    /// Previously published, but edit recipe, metadata, preset, target config, or tier upgraded.
    Modified,
    /// Identical fingerprint already `Published` at `>= required_tier`.
    Unchanged,
    /// Original missing locally and all original locations offline (`PublishOffline`).
    OfflineBlocked,
    /// Previously `Published` in `(target_id, scope_id)` but absent from current selection.
    Removed,
}

/// Per-item entry in [`PublishPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishPlanItem {
    /// Asset ID.
    pub asset_id: AssetId,
    /// Variant ID.
    pub variant_id: VariantId,
    /// Classification bucket.
    pub kind: PublishDiffKind,
    /// Disambiguated destination relative filename (`<stem>[_<variant>][_<short8>].<ext>`).
    pub rel_filename: String,
    /// Computed fingerprint.
    pub publish_fingerprint: [u8; 32],
    /// Selected source tier when readable (`None` when `OfflineBlocked` or `Removed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_tier: Option<PublishSourceTier>,
    /// Local readable source path when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,
    /// Prior [`PublishRecord`] if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<PublishRecord>,
    /// Missing offline location descriptions when `OfflineBlocked`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_replicas: Vec<String>,
}

/// Summary counters on [`PublishPlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishPlanSummary {
    /// Count of `New` items.
    pub new_count: usize,
    /// Count of `Modified` items.
    pub modified_count: usize,
    /// Count of `Unchanged` items (0 uploads).
    pub unchanged_count: usize,
    /// Count of `OfflineBlocked` items.
    pub offline_blocked_count: usize,
    /// Count of `Removed` items eligible for retract.
    pub removed_count: usize,
}

/// Dry-run / preflight plan for incremental publishing (`mudroom.publish_plan@v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishPlan {
    /// Schema tag (`"mudroom.publish_plan@v1"`).
    pub schema: String,
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Target config.
    pub target: PublishTargetConfig,
    /// Render preset.
    pub preset: PublishRenderPreset,
    /// Summary counters.
    pub summary: PublishPlanSummary,
    /// Per-item diff actions.
    pub items: Vec<PublishPlanItem>,
}

/// Execution report returned by [`execute_publish_plan`] (`mudroom.publish_report@v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishReport {
    /// Schema tag (`"mudroom.publish_report@v1"`).
    pub schema: String,
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Target ID.
    pub target_id: String,
    /// Uploaded / written item count.
    pub published: usize,
    /// Unchanged items skipped.
    pub skipped_unchanged: usize,
    /// Offline-blocked items skipped.
    pub skipped_offline: usize,
    /// Retracted items.
    pub retracted: usize,
    /// Recorded [`PublishRecord`] entries.
    pub records: Vec<PublishRecord>,
    /// Optional manifest output path (e.g., Apple Photos bundle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<PathBuf>,
}

/// Reads an existing [`PublishRecord`] from `state`, resolving any later retractions.
pub fn get_publish_record(
    state: &CatalogState,
    target_id: &str,
    scope_id: Option<&str>,
    asset_id: AssetId,
    variant_id: &VariantId,
) -> Option<PublishRecord> {
    let clean_target = sanitize_publish_uri(target_id);
    state.get_publish_record(&clean_target, scope_id, asset_id, variant_id)
}

/// Collects all stored [`PublishRecord`]s for `(target_id, scope_id)` across `state`.
pub fn list_publish_records(
    state: &CatalogState,
    target_id: &str,
    scope_id: Option<&str>,
) -> Vec<PublishRecord> {
    let clean_target = sanitize_publish_uri(target_id);
    let mut out = state.publish_records_for_target(&clean_target, scope_id);
    out.sort_by(|a, b| {
        a.asset_id
            .0
            .as_bytes()
            .cmp(b.asset_id.0.as_bytes())
            .then_with(|| a.variant_id.cmp(&b.variant_id))
    });
    out
}

/// Resolves an `ExistingLocation` name or endpoint URI against `configured` named endpoints or
/// active catalog asset locations.
pub fn resolve_existing_location_uri(
    state: &CatalogState,
    name_or_uri: &str,
    configured: &[(String, String)],
) -> Result<String> {
    for (name, uri) in configured {
        if name == name_or_uri || uri == name_or_uri {
            return Ok(uri.clone());
        }
    }
    let needle = name_or_uri.trim();
    for asset in state.active_assets() {
        for loc in &asset.locations {
            let s = loc.endpoint_uri.as_str();
            if s == needle
                || s.ends_with(&format!("/{needle}"))
                || s.trim_end_matches('/').rsplit('/').next() == Some(needle)
            {
                return Ok(s.to_owned());
            }
        }
    }
    Err(CatalogError::NotFound(format!(
        "existing location '{name_or_uri}' not found in configured remotes or catalog locations"
    )))
}

fn push_len_prefixed(h: &mut blake3::Hasher, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    h.update(&len.to_le_bytes());
    h.update(bytes);
}

/// Computes the deterministic length-prefixed `blake3` fingerprint for `(asset, variant, preset, target)`
/// covering recipe, metadata, render settings, and non-secret target config (`specs/catalog-view.md` §8.5).
pub fn compute_publish_fingerprint(
    asset: &Asset,
    variant: &Variant,
    preset: &PublishRenderPreset,
    target: &PublishTargetConfig,
) -> Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    h.update(b"mudroom.publish.fingerprint.v1\0");
    push_len_prefixed(&mut h, asset.id.0.as_bytes());
    push_len_prefixed(&mut h, variant.id.as_str().as_bytes());

    let recipe_bytes = serde_json::to_vec(&(&variant.look_profile_id, &variant.edit_delta))?;
    let recipe_hash = blake3::hash(&recipe_bytes);
    push_len_prefixed(&mut h, recipe_hash.as_bytes());

    // Hash canonical asset metadata excluding `published|*` tags so recording a publish
    // does not self-invalidate the fingerprint.
    let mut meta = asset.metadata.clone();
    meta.typed_tags
        .retain(|k, _| !k.canonical_key().starts_with("published|"));
    let meta_bytes = serde_json::to_vec(&meta)?;
    let meta_hash = blake3::hash(&meta_bytes);
    push_len_prefixed(&mut h, meta_hash.as_bytes());

    let preset_bytes = serde_json::to_vec(preset)?;
    let preset_hash = blake3::hash(&preset_bytes);
    push_len_prefixed(&mut h, preset_hash.as_bytes());

    let clean_tid = sanitize_publish_uri(&target.target_id);
    let clean_dest = sanitize_publish_uri(&target.destination_uri);
    let non_secret_target = (&clean_tid, &clean_dest, &target.scope_id);
    let target_bytes = serde_json::to_vec(&non_secret_target)?;
    let target_hash = blake3::hash(&target_bytes);
    push_len_prefixed(&mut h, target_hash.as_bytes());

    Ok(*h.finalize().as_bytes())
}

fn resolve_publish_source(
    asset: &Asset,
    search_roots: &[PathBuf],
    offline_policy: PublishOffline,
) -> (Option<(PathBuf, PublishSourceTier)>, Vec<String>) {
    let allow_proxy_fallback = offline_policy == PublishOffline::UseProxyIfAvailable;
    let mut missing_replicas = Vec::new();
    let mut proxy_candidate: Option<PathBuf> = None;

    for loc in &asset.locations {
        let mut resolved: Option<PathBuf> = None;
        if let Some(base) = loc.endpoint_uri.as_str().strip_prefix("file://") {
            let candidate = PathBuf::from(base).join(loc.rel_path.as_str());
            if candidate.is_file() {
                resolved = Some(candidate);
            }
        }
        if resolved.is_none() {
            for root in search_roots {
                let candidate = root.join(loc.rel_path.as_str());
                if candidate.is_file() {
                    resolved = Some(candidate);
                    break;
                }
            }
        }

        match (loc.role, resolved) {
            (LocationRole::Original | LocationRole::BackupCopy, Some(p)) => {
                return (Some((p, PublishSourceTier::FullOriginal)), Vec::new());
            }
            (LocationRole::Original | LocationRole::BackupCopy, None) => {
                missing_replicas.push(format!("{} ({})", loc.endpoint_uri, loc.rel_path));
            }
            (LocationRole::SmartPreview | LocationRole::PreviewCache, Some(p)) => {
                if proxy_candidate.is_none() {
                    proxy_candidate = Some(p);
                }
            }
            (LocationRole::SmartPreview | LocationRole::PreviewCache, None) => {}
        }
    }

    if allow_proxy_fallback && let Some(p) = proxy_candidate {
        return (
            Some((p, PublishSourceTier::SmartProxy2048)),
            missing_replicas,
        );
    }
    (None, missing_replicas)
}

fn base_stem_for_asset(asset: &Asset, local_path: Option<&Path>) -> String {
    if let Some(p) = local_path
        && let Some(stem) = p
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
    {
        return stem.to_owned();
    }
    if let Some(loc) = asset.locations.first()
        && let Some(stem) = Path::new(loc.rel_path.as_str())
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
    {
        return stem.to_owned();
    }
    asset.id.short_hex_8()
}

fn normalized_remote_filename(raw: &str) -> String {
    raw.strip_prefix("media/").unwrap_or(raw).to_owned()
}

fn allocate_publish_filename(
    asset: &Asset,
    variant: &Variant,
    local_path: Option<&Path>,
    prior: Option<&PublishRecord>,
    preset: &PublishRenderPreset,
    used_filenames: &mut BTreeSet<String>,
) -> String {
    let ext = preset.format.extension();
    if let Some(p) = prior
        && p.status == PublishStatus::Published
        && let Some(ref rid) = p.remote_item_id
    {
        let candidate = normalized_remote_filename(rid);
        if candidate.ends_with(&format!(".{ext}")) {
            used_filenames.insert(candidate.clone());
            return candidate;
        }
    }
    let stem = base_stem_for_asset(asset, local_path);
    let primary = if variant.is_master {
        format!("{stem}.{ext}")
    } else {
        format!("{stem}_{}.{ext}", variant.id)
    };
    if used_filenames.insert(primary.clone()) {
        return primary;
    }
    let disambig = if variant.is_master {
        format!("{stem}_{}.{ext}", asset.id.short_hex_8())
    } else {
        format!("{stem}_{}_{}.{ext}", variant.id, asset.id.short_hex_8())
    };
    if used_filenames.insert(disambig.clone()) {
        return disambig;
    }
    let mut seq = 2usize;
    loop {
        let candidate = format!("{stem}_{}_{seq}.{ext}", asset.id.short_hex_8());
        if used_filenames.insert(candidate.clone()) {
            return candidate;
        }
        seq += 1;
    }
}

/// Computes an incremental 3-way [`PublishPlan`] without performing any remote I/O or mutation.
pub fn plan_publish(
    state: &CatalogState,
    selector: &EditSelector,
    variant_selector: &str,
    mut target: PublishTargetConfig,
    preset: PublishRenderPreset,
    search_roots: &[PathBuf],
) -> Result<PublishPlan> {
    target.target_id = sanitize_publish_uri(&target.target_id);
    target.destination_uri = sanitize_publish_uri(&target.destination_uri);
    if matches!(target.target_kind, PublishTargetKind::CustomUri) {
        target.target_kind = PublishTargetKind::infer_from_uri(&target.destination_uri);
    }

    let targets = select_edit_targets(state, selector, variant_selector, None)?;
    let mut items = Vec::with_capacity(targets.len());
    let mut summary = PublishPlanSummary::default();
    let mut selected_keys: BTreeSet<(AssetKey, VariantId)> = BTreeSet::new();

    for (asset, vid, _) in &targets {
        selected_keys.insert((AssetKey(asset.id), vid.clone()));
    }

    // Reserve filenames already occupied by previously published items in this target/scope
    // (unless they are scheduled to be retracted in this plan), so colliding basenames never
    // steal an existing published item's slot.
    let existing_records =
        list_publish_records(state, &target.target_id, target.scope_id.as_deref());
    let mut used_filenames: BTreeSet<String> = BTreeSet::new();
    let will_retract = target.retract_removed && target.scope_id.is_some();
    for rec in &existing_records {
        let key = (AssetKey(rec.asset_id), rec.variant_id.clone());
        if rec.status == PublishStatus::Published
            && (!will_retract || selected_keys.contains(&key))
            && let Some(ref rid) = rec.remote_item_id
        {
            used_filenames.insert(normalized_remote_filename(rid));
        }
    }

    for (asset, vid, _) in &targets {
        let variant = asset
            .variants
            .get(vid)
            .cloned()
            .unwrap_or_else(Variant::master);
        let fp = compute_publish_fingerprint(asset, &variant, &preset, &target)?;
        let prior = get_publish_record(
            state,
            &target.target_id,
            target.scope_id.as_deref(),
            asset.id,
            vid,
        );
        let (source, missing_replicas) =
            resolve_publish_source(asset, search_roots, target.offline_policy);
        let local_ref = source.as_ref().map(|(p, _)| p.as_path());
        let rel_filename = allocate_publish_filename(
            asset,
            &variant,
            local_ref,
            prior.as_ref(),
            &preset,
            &mut used_filenames,
        );

        let (kind, source_tier, local_path) = match source {
            None => {
                summary.offline_blocked_count += 1;
                (PublishDiffKind::OfflineBlocked, None, None)
            }
            Some((path, tier)) => {
                let is_unchanged = !target.force
                    && prior.as_ref().is_some_and(|p| {
                        p.status == PublishStatus::Published
                            && p.publish_fingerprint == fp
                            && p.source_tier >= tier
                    });
                if is_unchanged {
                    summary.unchanged_count += 1;
                    (PublishDiffKind::Unchanged, Some(tier), Some(path))
                } else if prior
                    .as_ref()
                    .is_some_and(|p| p.status == PublishStatus::Published)
                {
                    summary.modified_count += 1;
                    (PublishDiffKind::Modified, Some(tier), Some(path))
                } else {
                    summary.new_count += 1;
                    (PublishDiffKind::New, Some(tier), Some(path))
                }
            }
        };

        items.push(PublishPlanItem {
            asset_id: asset.id,
            variant_id: vid.clone(),
            kind,
            rel_filename,
            publish_fingerprint: fp,
            source_tier,
            local_path,
            prior,
            missing_replicas,
        });
    }

    if target.retract_removed && target.scope_id.is_some() {
        for rec in existing_records {
            if rec.status == PublishStatus::Published
                && !selected_keys.contains(&(AssetKey(rec.asset_id), rec.variant_id.clone()))
            {
                summary.removed_count += 1;
                let rel_filename = rec
                    .remote_item_id
                    .as_deref()
                    .map(normalized_remote_filename)
                    .unwrap_or_else(|| {
                        format!(
                            "{}.{}",
                            rec.asset_id.short_hex_8(),
                            preset.format.extension()
                        )
                    });
                items.push(PublishPlanItem {
                    asset_id: rec.asset_id,
                    variant_id: rec.variant_id.clone(),
                    kind: PublishDiffKind::Removed,
                    rel_filename,
                    publish_fingerprint: rec.publish_fingerprint,
                    source_tier: None,
                    local_path: None,
                    prior: Some(rec),
                    missing_replicas: Vec::new(),
                });
            }
        }
    }

    Ok(PublishPlan {
        schema: PUBLISH_PLAN_SCHEMA.to_owned(),
        catalog_id: state.catalog_id.clone(),
        target,
        preset,
        summary,
        items,
    })
}

/// Rendered deliverable ready to write or upload to a [`PublishDestination`].
#[derive(Debug, Clone)]
pub struct RenderedPublishAsset {
    /// Target asset ID.
    pub asset_id: AssetId,
    /// Target variant ID.
    pub variant_id: VariantId,
    /// Relative destination filename (`<stem>_<variant>.<ext>`).
    pub rel_filename: String,
    /// Encoded image payload bytes.
    pub image_bytes: Vec<u8>,
    /// Optional companion `.xmp` XML payload.
    pub sidecar_xmp: Option<String>,
    /// Rendered source tier.
    pub source_tier: PublishSourceTier,
}

/// Builds an XMP sidecar XML packet honoring `policy` (`None` under `StripAllExceptColor`).
pub fn build_policy_xmp_sidecar(
    asset: &Asset,
    policy: MetadataPolicy,
    budget: &ResourceBudget,
) -> Result<Option<String>> {
    if policy == MetadataPolicy::StripAllExceptColor {
        return Ok(None);
    }
    let scrubbed_asset;
    let src_asset = match policy {
        MetadataPolicy::KeepAll => asset,
        MetadataPolicy::WebSafe {
            strip_gps,
            keep_copyright,
            ..
        } => {
            let mut copy = asset.clone();
            if strip_gps {
                copy.metadata.gps = None;
                copy.metadata.iptc.city = None;
                copy.metadata.iptc.state = None;
                copy.metadata.iptc.country = None;
                copy.metadata.iptc.country_code = None;
            }
            if !keep_copyright {
                copy.metadata.iptc.credit = None;
                copy.metadata.iptc.source = None;
            }
            scrubbed_asset = copy;
            &scrubbed_asset
        }
        MetadataPolicy::StripAllExceptColor => return Ok(None),
    };
    let raw_xml = XmpSidecar::from_asset(src_asset).to_xml_string()?;
    if policy == MetadataPolicy::KeepAll {
        return Ok(Some(raw_xml));
    }
    let scrubbed = libimg_core::scrub_xmp(raw_xml.as_bytes(), policy, budget)
        .map_err(|e| CatalogError::Io(format!("scrub XMP sidecar: {e}")))?;
    match scrubbed {
        Some(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| CatalogError::Io(format!("scrubbed XMP UTF-8: {e}"))),
        None => Ok(None),
    }
}

/// Renders one [`PublishPlanItem`] through `libimg` (`apply_mudroom_edit_to_frame` + optional resize +
/// `encode_linear_frame`).
pub fn render_publish_item(
    asset: &Asset,
    variant: &Variant,
    item: &PublishPlanItem,
    preset: &PublishRenderPreset,
    budget: &ResourceBudget,
) -> Result<RenderedPublishAsset> {
    let source_path = item.local_path.as_ref().ok_or_else(|| {
        CatalogError::NotFound(format!("offline asset '{}' has no local source", asset.id))
    })?;
    let tier = item.source_tier.unwrap_or(PublishSourceTier::FullOriginal);
    let mut frame = decode_path_to_linear(
        source_path,
        budget,
        tier == PublishSourceTier::SmartProxy2048,
    )?;
    apply_mudroom_edit_to_frame(&mut frame, &variant.edit_delta, None, None, budget)?;

    if let Some(max_edge) = preset.max_edge_px
        && max_edge > 0
    {
        let cur_max = frame.width.max(frame.height);
        if cur_max > max_edge {
            let scale = f64::from(max_edge) / f64::from(cur_max);
            let nw = ((f64::from(frame.width) * scale).round() as u32).max(1);
            let nh = ((f64::from(frame.height) * scale).round() as u32).max(1);
            let (dst_w, dst_h, resized) = SpatialOp::Lanczos3Resize {
                dst_width: nw,
                dst_height: nh,
                border: BorderMode::Clamp,
            }
            .apply_rgba_f32(frame.width, frame.height, &frame.rgba_f32)
            .map_err(|e| CatalogError::Io(format!("Lanczos3Resize: {e}")))?;
            frame.width = dst_w;
            frame.height = dst_h;
            frame.rgba_f32 = resized;
        }
    }

    let xmp_xml = if preset.embed_xmp || preset.write_sidecar_xmp {
        build_policy_xmp_sidecar(asset, preset.metadata_policy, budget)?
    } else {
        None
    };

    let image_bytes = encode_linear_frame(
        &frame,
        preset.format,
        preset.metadata_policy,
        if preset.embed_xmp {
            xmp_xml.as_deref().map(str::as_bytes)
        } else {
            None
        },
        budget,
    )?;

    let rel_filename = if !item.rel_filename.is_empty() {
        item.rel_filename.clone()
    } else {
        let stem = base_stem_for_asset(asset, Some(source_path));
        if variant.is_master {
            format!("{stem}.{}", preset.format.extension())
        } else {
            format!("{stem}_{}.{}", variant.id, preset.format.extension())
        }
    };

    Ok(RenderedPublishAsset {
        asset_id: asset.id,
        variant_id: variant.id.clone(),
        rel_filename,
        image_bytes,
        sidecar_xmp: if preset.write_sidecar_xmp {
            xmp_xml
        } else {
            None
        },
        source_tier: tier,
    })
}

/// Receipt returned by a [`PublishDestination`] after delivering one asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishUploadReceipt {
    /// Remote item ID for in-place replace or retract.
    pub remote_item_id: Option<String>,
    /// Canonical remote permalink.
    pub remote_url: Option<String>,
}

/// Extensible destination adapter for publishing rendered deliverables (`file://`, `applephotos://`,
/// `mudroom-io` cloud/NAS endpoints, etc.).
pub trait PublishDestination: Send + Sync {
    /// Whether this destination supports retracting previously published items.
    fn supports_retract(&self) -> bool {
        false
    }
    /// Uploads or replaces `rendered` on the destination.
    fn publish_item(
        &mut self,
        rendered: &RenderedPublishAsset,
        prior: Option<&PublishRecord>,
    ) -> Result<PublishUploadReceipt>;
    /// Retracts a previously published item when `supports_retract()` is true.
    fn retract_item(&mut self, _prior: &PublishRecord) -> Result<()> {
        Err(CatalogError::invalid_field(
            "destination",
            "retract not supported by destination",
        ))
    }
    /// Finalizes destination state (e.g., writes `apple_photos_manifest.json`).
    fn finalize(&mut self) -> Result<Option<PathBuf>> {
        Ok(None)
    }
}

/// Local filesystem directory publisher (`file:///...`).
#[derive(Debug, Clone)]
pub struct LocalDirectoryPublisher {
    root: PathBuf,
}

impl LocalDirectoryPublisher {
    /// Creates a publisher targeting `root` (verified via [`RelPath`] to prevent traversal).
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl PublishDestination for LocalDirectoryPublisher {
    fn supports_retract(&self) -> bool {
        true
    }

    fn publish_item(
        &mut self,
        rendered: &RenderedPublishAsset,
        _prior: Option<&PublishRecord>,
    ) -> Result<PublishUploadReceipt> {
        std::fs::create_dir_all(&self.root)?;
        let rel = RelPath::parse(&rendered.rel_filename)?;
        let out_path = self.root.join(rel.as_str());
        std::fs::write(&out_path, &rendered.image_bytes)?;
        if let Some(ref xmp) = rendered.sidecar_xmp {
            let sidecar = out_path.with_extension("xmp");
            std::fs::write(&sidecar, xmp.as_bytes())?;
        }
        let abs = std::fs::canonicalize(&out_path).unwrap_or(out_path);
        Ok(PublishUploadReceipt {
            remote_item_id: Some(rel.as_str().to_owned()),
            remote_url: Some(format!("file://{}", abs.display())),
        })
    }

    fn retract_item(&mut self, prior: &PublishRecord) -> Result<()> {
        if let Some(ref item_id) = prior.remote_item_id {
            let rel = RelPath::parse(item_id)?;
            let target = self.root.join(rel.as_str());
            if target.is_file() {
                std::fs::remove_file(&target)?;
            }
            let sidecar = target.with_extension("xmp");
            if sidecar.is_file() {
                std::fs::remove_file(&sidecar)?;
            }
        }
        Ok(())
    }
}

/// Portable `ApplePhotosManifest` bundle publisher (`applephotos://...` on Linux/Windows/macOS).
#[derive(Debug, Clone)]
pub struct ApplePhotosBundlePublisher {
    bundle_dir: PathBuf,
    album_name: String,
    assets: Vec<ApplePhotosManifestAsset>,
    album_refs: Vec<String>,
    retracted_refs: BTreeSet<String>,
}

impl ApplePhotosBundlePublisher {
    /// Creates an Apple Photos bundle publisher targeting `bundle_dir` and `album_name`.
    pub fn new(bundle_dir: PathBuf, album_name: impl Into<String>) -> Self {
        Self {
            bundle_dir,
            album_name: album_name.into(),
            assets: Vec::new(),
            album_refs: Vec::new(),
            retracted_refs: BTreeSet::new(),
        }
    }
}

impl PublishDestination for ApplePhotosBundlePublisher {
    fn supports_retract(&self) -> bool {
        true
    }

    fn publish_item(
        &mut self,
        rendered: &RenderedPublishAsset,
        _prior: Option<&PublishRecord>,
    ) -> Result<PublishUploadReceipt> {
        let media_dir = self.bundle_dir.join("media");
        std::fs::create_dir_all(&media_dir)?;
        let rel = RelPath::parse(&rendered.rel_filename)?;
        let out_path = media_dir.join(rel.as_str());
        std::fs::write(&out_path, &rendered.image_bytes)?;
        if let Some(ref xmp) = rendered.sidecar_xmp {
            std::fs::write(out_path.with_extension("xmp"), xmp.as_bytes())?;
        }
        let media_rel = RelPath::parse(&format!("media/{}", rel.as_str()))?;
        let ref_str = media_rel.as_str().to_owned();
        self.retracted_refs.remove(&ref_str);
        self.assets.push(ApplePhotosManifestAsset {
            rel_path: ref_str.clone(),
            blake3: Some(rendered.asset_id.to_hex()),
            ..Default::default()
        });
        if !self.album_refs.contains(&ref_str) {
            self.album_refs.push(ref_str.clone());
        }
        Ok(PublishUploadReceipt {
            remote_item_id: Some(ref_str),
            remote_url: Some(format!(
                "applephotos://{}/{}",
                self.album_name,
                rel.as_str()
            )),
        })
    }

    fn retract_item(&mut self, prior: &PublishRecord) -> Result<()> {
        if let Some(ref item_id) = prior.remote_item_id {
            let rel = RelPath::parse(item_id)?;
            let target = self.bundle_dir.join(rel.as_str());
            if target.is_file() {
                std::fs::remove_file(&target)?;
            }
            let sidecar = target.with_extension("xmp");
            if sidecar.is_file() {
                std::fs::remove_file(&sidecar)?;
            }
            self.retracted_refs.insert(rel.as_str().to_owned());
        }
        Ok(())
    }

    fn finalize(&mut self) -> Result<Option<PathBuf>> {
        std::fs::create_dir_all(&self.bundle_dir)?;
        let manifest_path = self.bundle_dir.join(APPLE_PHOTOS_MANIFEST_NAME);
        let album_id = format!("album:{}", self.album_name);

        let existing = if manifest_path.is_file() {
            let raw = std::fs::read_to_string(&manifest_path)?;
            Some(serde_json::from_str::<ApplePhotosManifest>(&raw)?)
        } else {
            None
        };

        let mut merged_assets: BTreeMap<String, ApplePhotosManifestAsset> = BTreeMap::new();
        let mut merged_album_refs: Vec<String> = Vec::new();
        let mut other_albums: Vec<ApplePhotosManifestAlbum> = Vec::new();

        if let Some(prev) = existing {
            for a in prev.assets {
                if !self.retracted_refs.contains(&a.rel_path) {
                    merged_assets.insert(a.rel_path.clone(), a);
                }
            }
            for alb in prev.albums {
                if alb.id == album_id {
                    for r in alb.asset_refs {
                        if !self.retracted_refs.contains(&r) && !merged_album_refs.contains(&r) {
                            merged_album_refs.push(r);
                        }
                    }
                } else {
                    other_albums.push(alb);
                }
            }
        }

        for a in &self.assets {
            merged_assets.insert(a.rel_path.clone(), a.clone());
        }
        for r in &self.album_refs {
            if !self.retracted_refs.contains(r) && !merged_album_refs.contains(r) {
                merged_album_refs.push(r.clone());
            }
        }

        let mut albums = vec![ApplePhotosManifestAlbum {
            id: album_id,
            title: self.album_name.clone(),
            parent_id: None,
            is_folder: false,
            asset_refs: merged_album_refs,
        }];
        albums.extend(other_albums);

        let manifest = ApplePhotosManifest {
            schema_version: 1,
            albums,
            assets: merged_assets.into_values().collect(),
        };
        std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
        Ok(Some(manifest_path))
    }
}

/// Executes a [`PublishPlan`] against `dest`, atomically appending CRDT
/// [`CatalogOp::RecordPublish`] / [`CatalogOp::RetractPublish`] events for every uploaded or
/// retracted item so repeated runs are idempotent.
pub fn execute_publish_plan(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    plan: &PublishPlan,
    dest: &mut dyn PublishDestination,
    budget: &ResourceBudget,
) -> Result<(Vec<CatalogEvent>, PublishReport)> {
    if plan.target.offline_policy == PublishOffline::FailIfAnyOffline
        && plan.summary.offline_blocked_count > 0
    {
        return Err(CatalogError::NotFound(format!(
            "cannot publish: {} item(s) are offline and offline policy is fail_if_any_offline",
            plan.summary.offline_blocked_count
        )));
    }

    let clean_target_id = sanitize_publish_uri(&plan.target.target_id);
    let first_ts = clock.tick(now_ms);
    let batch_id = BatchId::generate(
        &first_ts.actor_id,
        first_ts.wall_ms,
        first_ts.logical,
        &format!("publish:{clean_target_id}"),
    );
    let mut records = Vec::new();
    let mut events = Vec::new();
    let mut published = 0usize;
    let mut skipped_unchanged = 0usize;
    let mut skipped_offline = 0usize;
    let mut retracted = 0usize;

    for item in &plan.items {
        match item.kind {
            PublishDiffKind::Unchanged => {
                skipped_unchanged += 1;
            }
            PublishDiffKind::OfflineBlocked => {
                skipped_offline += 1;
            }
            PublishDiffKind::New | PublishDiffKind::Modified => {
                let asset = state
                    .get_asset(item.asset_id)
                    .ok_or_else(|| CatalogError::NotFound(format!("asset '{}'", item.asset_id)))?;
                let variant = asset
                    .variants
                    .get(&item.variant_id)
                    .cloned()
                    .unwrap_or_else(Variant::master);
                let rendered = render_publish_item(&asset, &variant, item, &plan.preset, budget)?;
                let receipt = dest.publish_item(&rendered, item.prior.as_ref())?;
                published += 1;
                let rec = PublishRecord {
                    target_id: clean_target_id.clone(),
                    scope_id: plan.target.scope_id.clone(),
                    asset_id: item.asset_id,
                    variant_id: item.variant_id.clone(),
                    publish_fingerprint: item.publish_fingerprint,
                    source_tier: rendered.source_tier,
                    remote_item_id: receipt.remote_item_id,
                    remote_url: receipt.remote_url.map(|u| sanitize_publish_uri(&u)),
                    published_at_ms: now_ms,
                    status: PublishStatus::Published,
                };
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::RecordPublish {
                        record: rec.clone(),
                    },
                )?);
                records.push(rec);
            }
            PublishDiffKind::Removed => {
                if let Some(ref prior) = item.prior
                    && dest.supports_retract()
                {
                    dest.retract_item(prior)?;
                    retracted += 1;
                    let mut next = prior.clone();
                    next.target_id = clean_target_id.clone();
                    next.remote_url = next.remote_url.map(|u| sanitize_publish_uri(&u));
                    next.status = PublishStatus::Retracted;
                    next.published_at_ms = now_ms;
                    events.push(CatalogEvent::with_batch(
                        clock.tick(now_ms),
                        batch_id.clone(),
                        CatalogOp::RetractPublish {
                            target_id: next.target_id.clone(),
                            scope_id: next.scope_id.clone(),
                            asset_id: next.asset_id,
                            variant_id: next.variant_id.clone(),
                            retracted_at_ms: now_ms,
                        },
                    )?);
                    records.push(next);
                }
            }
        }
    }

    let manifest_path = dest.finalize()?;
    state.apply_events(&events)?;

    Ok((
        events,
        PublishReport {
            schema: PUBLISH_REPORT_SCHEMA.to_owned(),
            catalog_id: state.catalog_id.clone(),
            target_id: clean_target_id,
            published,
            skipped_unchanged,
            skipped_offline,
            retracted,
            records,
            manifest_path,
        },
    ))
}

fn validate_apple_album_segment(album: &str) -> Result<()> {
    if album.is_empty()
        || album == "."
        || album == ".."
        || album.contains('/')
        || album.contains('\\')
        || album.contains("..")
        || album.chars().any(char::is_control)
    {
        return Err(CatalogError::invalid_field(
            "destination_uri",
            format!("applephotos:// album name '{album}' contains unsafe path characters"),
        ));
    }
    Ok(())
}

/// Opens a built-in local [`PublishDestination`] (`file://...` or `applephotos://...`).
pub fn open_builtin_publish_destination(
    destination_uri: &str,
    default_bundle_dir: Option<&Path>,
) -> Result<Box<dyn PublishDestination>> {
    if let Some(dir) = destination_uri.strip_prefix("file://") {
        return Ok(Box::new(LocalDirectoryPublisher::new(PathBuf::from(dir))));
    }
    if let Some(rest) = destination_uri.strip_prefix("applephotos://") {
        let album = rest.trim_matches('/');
        let album_name = if album.is_empty() { "Mudroom" } else { album };
        let bundle_dir = match default_bundle_dir {
            Some(d) => d.to_path_buf(),
            None => {
                validate_apple_album_segment(album_name)?;
                PathBuf::from(format!("{album_name}.applephotos"))
            }
        };
        return Ok(Box::new(ApplePhotosBundlePublisher::new(
            bundle_dir, album_name,
        )));
    }
    let parsed = EndpointUri::parse(destination_uri)
        .map_err(|e| CatalogError::invalid_field("destination_uri", e.to_string()))?;
    Err(CatalogError::invalid_field(
        "destination_uri",
        format!(
            "destination scheme '{:?}' requires mudroom-io transport adapter",
            parsed.scheme()
        ),
    ))
}

impl CatalogCheckout {
    /// Executes a [`PublishPlan`] against `dest` and persists `PublishRecord` CRDT events.
    pub fn execute_publish(
        &self,
        now_ms: i64,
        plan: &PublishPlan,
        dest: &mut dyn PublishDestination,
        budget: &ResourceBudget,
    ) -> Result<PublishReport> {
        let (mut state, _) = self.load_canonical_state()?;
        let mut clock = HlcClock::new(self.manifest().actor_id.clone(), now_ms);
        if let Some(wm) = state.actor_watermarks.get(&self.manifest().actor_id) {
            clock.receive(now_ms, wm);
        }
        let (events, report) =
            execute_publish_plan(&mut state, &mut clock, now_ms, plan, dest, budget)?;
        self.record_local_events(&events)?;
        Ok(report)
    }
}

/// Checks whether a variant's `VariantRef` exists in `state`.
pub fn variant_ref_exists(state: &CatalogState, vref: &VariantRef) -> bool {
    state.get_asset(vref.asset_id).is_some_and(|a| {
        vref.variant_id == VariantId::master() || a.variants.contains_key(&vref.variant_id)
    })
}
