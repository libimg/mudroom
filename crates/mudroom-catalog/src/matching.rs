//! Perceptual + EXIF/metadata matching, offline surrogate promotion, incremental ingest,
//! and broken/offline location relinking for Mudroom catalogs.

use std::{
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use libimg_codec::{
    ContainerKind, DecodedImage, MetadataProbeOptions, decode_jpeg, decode_png, decode_tiff,
    probe_container_metadata, sniff_container,
};
use libimg_core::{ChannelLayout, ResourceBudget, SampleType};
use libimg_io::FileSource;
use mudroom_core::{
    AssetId, CaptureFingerprint, DEFAULT_PERCEPTUAL_MAX_HAMMING, EndpointUri, LocationRole,
    RelPath, compute_perceptual_hashes_luma8, compute_perceptual_hashes_luma16,
    compute_perceptual_hashes_rgb8, compute_perceptual_hashes_rgb16,
    compute_perceptual_hashes_rgba8, compute_perceptual_hashes_rgba16, hamming_distance,
    parse_timestamp_utc_ms,
};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::{
    common::{
        dir_endpoint_uri, foreign_scalar_value, hash_file_blake3, make_event, now_unix_ms,
        sanitize_rel_path,
    },
    crdt::{CatalogEvent, CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result},
    model::{
        Asset, AssetKey, LinkActionKind, LinkSuggestion, LinkSuggestionStatus, LocationBinding,
        truncate_clean_text,
    },
    xmp::{self, XmpSidecar},
};

const NS_XMP_MM: &str = "http://ns.adobe.com/xap/1.0/mm/";

const DEFAULT_MATCH_PROBES_MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
const DEFAULT_CAPTURE_TIME_TOLERANCE_MS: i64 = 2_000;
const FUZZY_CAPTURE_TIME_TOLERANCE_MS: i64 = 60_000;
const MAX_SUGGESTIONS_PER_ITEM: usize = 3;

/// Tuning parameters for the 3-tier matching engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchOptions {
    /// Maximum 64-bit Hamming distance considered for Tier 2 perceptual matching (default `8`).
    pub max_hamming: u32,
    /// Capture timestamp tolerance in milliseconds for exact/near-exact shot match (default `2000`).
    pub capture_time_tolerance_ms: i64,
}

impl Default for MatchOptions {
    fn default() -> Self {
        Self {
            max_hamming: DEFAULT_PERCEPTUAL_MAX_HAMMING,
            capture_time_tolerance_ms: DEFAULT_CAPTURE_TIME_TOLERANCE_MS,
        }
    }
}

/// Extracted identity, location metadata, and capture/perceptual fingerprint for a local media file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbedMediaFile {
    /// Full content-addressed `blake3` digest of the file bytes.
    pub asset_id: AssetId,
    /// File length in bytes.
    pub byte_len: u64,
    /// File modification timestamp in Unix nanoseconds if available.
    pub mtime_ns: Option<i64>,
    /// Uppercase format tag (e.g. `"CR3"`, `"JPG"`, `"DNG"`).
    pub format: Option<String>,
    /// Normalized capture + perceptual fingerprint.
    pub fingerprint: CaptureFingerprint,
    /// Optional paired `.xmp` sidecar relative path if found on disk.
    pub sidecar_rel_path: Option<RelPath>,
    /// Optional `blake3` of paired `.xmp` sidecar bytes.
    pub sidecar_blake3: Option<AssetId>,
}

/// Single scored candidate returned by the matching engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchCandidate {
    /// Candidate asset ID in the existing catalog.
    pub asset_id: AssetId,
    /// Whether the existing catalog asset is currently marked as an offline/preview surrogate.
    pub is_surrogate: bool,
    /// Normalized confidence score in `0.0..=1.0`.
    pub confidence: f32,
    /// Human-readable matching signals & penalties.
    pub reasons: Vec<String>,
    /// Computed dHash Hamming distance when both hashes were present.
    pub dhash_distance: Option<u32>,
    /// Computed pHash Hamming distance when both hashes were present.
    pub phash_distance: Option<u32>,
    /// Whether `xmp_document_id`, `xmp_original_document_id`, or `external_id` matched directly.
    pub strong_id_match: bool,
}

/// 3-tier match result for an incoming file against a [`CatalogState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub enum MatchOutcome {
    /// Tier 1: Exact `blake3` digest match (including alias redirects).
    ExactBlake3 {
        /// Canonical asset ID.
        asset_id: AssetId,
    },
    /// Tier 2: High-confidence unique non-exact match suitable for auto-link or surrogate promotion.
    AutoMatch {
        /// Winning candidate.
        candidate: MatchCandidate,
    },
    /// Tier 3: Lower-confidence or tied candidates requiring user confirmation.
    Suggested {
        /// Ranked candidate list (top 1..=3).
        candidates: Vec<MatchCandidate>,
    },
    /// No credible match found in the catalog.
    NoMatch,
}

/// Action recorded during [`ingest_paths_into_state`] or [`relink_catalog_paths`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestActionKind {
    /// Created a new catalog asset.
    CreatedAsset,
    /// Attached location onto an existing exact `blake3` asset (Tier 1).
    AttachedExact,
    /// Automatically promoted an offline surrogate to canonical `blake3` (Tier 2).
    PromotedSurrogate,
    /// Automatically attached location onto a canonical asset via perceptual/metadata match (Tier 2).
    AutoLinkedLocation,
    /// Created an asset (when requested) and emitted a pending Tier 3 [`LinkSuggestion`].
    SuggestedLink,
    /// Relinked a missing location binding on an existing asset.
    RelinkedLocation,
}

/// Per-file summary emitted by ingest / relink operations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestItemReport {
    /// Relative path under the endpoint.
    pub rel_path: String,
    /// Incoming file `blake3` ID.
    pub incoming_asset_id: AssetId,
    /// Resolved target canonical asset ID (or incoming ID if newly created).
    pub target_asset_id: AssetId,
    /// Action taken.
    pub action: IngestActionKind,
    /// Optional suggestion IDs emitted for Tier 3 review.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestion_ids: Vec<String>,
    /// Match rationale if matched or suggested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
}

/// Aggregate report returned by [`ingest_paths_into_state`] and [`relink_catalog_paths`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IngestReport {
    /// Number of media files scanned.
    pub files_scanned: usize,
    /// Tier 1 exact `blake3` matches.
    pub exact_matches: usize,
    /// Tier 2 automatic surrogate promotions.
    pub surrogates_promoted: usize,
    /// Tier 2 automatic location attachments.
    pub auto_linked: usize,
    /// New assets created.
    pub assets_created: usize,
    /// Tier 3 link suggestions newly emitted (`Pending`).
    pub suggestions_created: usize,
    /// Relinked missing location bindings.
    pub relinked_locations: usize,
    /// Non-fatal warnings (e.g. skipped unreadable files).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Per-file details.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<IngestItemReport>,
}

/// Options controlling [`ingest_paths_into_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestOptions {
    /// Semantic role assigned to ingested location bindings.
    pub role: LocationRole,
    /// Optional explicit storage endpoint URI (defaults to `file://<root>`).
    pub endpoint_uri: Option<EndpointUri>,
    /// Optional root directory for computing relative paths when ingesting files/dirs.
    pub root_dir: Option<PathBuf>,
    /// Matching engine tolerances.
    pub match_opts: MatchOptions,
    /// When `true` (default), Tier 3 ambiguous files are also created as assets alongside their suggestion.
    pub create_new_on_ambiguous: bool,
    /// Preview actions without mutating the catalog.
    pub dry_run: bool,
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            role: LocationRole::Original,
            endpoint_uri: None,
            root_dir: None,
            match_opts: MatchOptions::default(),
            create_new_on_ambiguous: true,
            dry_run: false,
        }
    }
}

/// Options controlling [`relink_catalog_paths`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelinkOptions {
    /// Semantic role assigned to relinked files.
    pub role: LocationRole,
    /// Matching tolerances.
    pub match_opts: MatchOptions,
    /// When `true`, removes previously-missing (`present == false`) bindings on matched assets.
    pub replace_missing: bool,
    /// Preview relink actions without mutating the catalog.
    pub dry_run: bool,
}

impl Default for RelinkOptions {
    fn default() -> Self {
        Self {
            role: LocationRole::Original,
            match_opts: MatchOptions::default(),
            replace_missing: false,
            dry_run: false,
        }
    }
}

fn format_from_path_or_sniff(path: &Path, kind: ContainerKind) -> Option<String> {
    if let Some(ext) = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(ext.to_ascii_uppercase());
    }
    match kind {
        ContainerKind::Jpeg => Some("JPG".to_owned()),
        ContainerKind::Png => Some("PNG".to_owned()),
        ContainerKind::Tiff => Some("TIF".to_owned()),
        ContainerKind::Webp => Some("WEBP".to_owned()),
        ContainerKind::Isobmff => Some("HEIF".to_owned()),
        _ => None,
    }
}

fn compute_hashes_from_decoded(img: &DecodedImage) -> Option<(u64, u64)> {
    if img.spec.format.is_planar {
        return None;
    }
    let w = usize::try_from(img.spec.width).ok()?;
    let h = usize::try_from(img.spec.height).ok()?;
    match (img.spec.format.layout, img.spec.format.sample_type) {
        (ChannelLayout::Rgb, SampleType::U8) => compute_perceptual_hashes_rgb8(&img.data, w, h),
        (ChannelLayout::Rgba, SampleType::U8) => compute_perceptual_hashes_rgba8(&img.data, w, h),
        (ChannelLayout::Gray, SampleType::U8) => compute_perceptual_hashes_luma8(&img.data, w, h),
        (ChannelLayout::Rgb, SampleType::U16) => {
            let u16s = bytes_to_u16_ne(&img.data)?;
            compute_perceptual_hashes_rgb16(&u16s, w, h)
        }
        (ChannelLayout::Rgba, SampleType::U16) => {
            let u16s = bytes_to_u16_ne(&img.data)?;
            compute_perceptual_hashes_rgba16(&u16s, w, h)
        }
        (ChannelLayout::Gray, SampleType::U16) => {
            let u16s = bytes_to_u16_ne(&img.data)?;
            compute_perceptual_hashes_luma16(&u16s, w, h)
        }
        (ChannelLayout::GrayAlpha, SampleType::U8) => {
            let npx = w.checked_mul(h)?;
            if img.data.len() != npx.checked_mul(2)? {
                return None;
            }
            let luma: Vec<u8> = img.data.as_chunks::<2>().0.iter().map(|c| c[0]).collect();
            compute_perceptual_hashes_luma8(&luma, w, h)
        }
        _ => None,
    }
}

fn bytes_to_u16_ne(bytes: &[u8]) -> Option<Vec<u16>> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    Some(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_ne_bytes([c[0], c[1]]))
            .collect(),
    )
}

fn decode_raster_for_hash(
    bytes: &[u8],
    kind: ContainerKind,
    budget: &ResourceBudget,
) -> Option<DecodedImage> {
    match kind {
        ContainerKind::Jpeg => decode_jpeg(bytes, budget).ok(),
        ContainerKind::Png => decode_png(bytes, budget).ok(),
        ContainerKind::Tiff => decode_tiff(bytes, budget).ok(),
        _ => None,
    }
}

fn normalize_exif_offset(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.eq_ignore_ascii_case("Z") {
        return Some("Z".to_owned());
    }
    let bytes = s.as_bytes();
    if (bytes[0] == b'+' || bytes[0] == b'-')
        && bytes.len() == 5
        && bytes[1..].iter().all(u8::is_ascii_digit)
    {
        return Some(format!("{}:{}", &s[..3], &s[3..]));
    }
    if (bytes[0] == b'+' || bytes[0] == b'-')
        && bytes.len() == 6
        && bytes[3] == b':'
        && bytes[1..3].iter().all(u8::is_ascii_digit)
        && bytes[4..6].iter().all(u8::is_ascii_digit)
    {
        return Some(s.to_owned());
    }
    None
}

fn parse_exif_capture_timestamp_ms(
    ct: &str,
    subsec: Option<&str>,
    offset: Option<&str>,
) -> Option<i64> {
    let trimmed = ct.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut base = trimmed.to_owned();
    let bytes = base.as_bytes();
    if bytes.len() >= 19
        && bytes[4] == b':'
        && bytes[7] == b':'
        && (bytes[10] == b' ' || bytes[10] == b'T')
    {
        base.replace_range(4..5, "-");
        base.replace_range(7..8, "-");
        base.replace_range(10..11, "T");
    }

    let has_tz = base.ends_with('Z')
        || base.ends_with('z')
        || base
            .get(19..)
            .is_some_and(|tail| tail.contains('+') || tail.contains('-'));
    let has_frac = base.get(19..).is_some_and(|tail| tail.contains('.'));

    let clean_subsec = subsec
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    let clean_offset = offset.and_then(normalize_exif_offset);

    if !has_tz {
        let mut composed = base.clone();
        if !has_frac && let Some(ss) = clean_subsec {
            composed.push('.');
            composed.push_str(ss);
        }
        if let Some(ref off) = clean_offset {
            composed.push_str(off);
        } else {
            composed.push('Z');
        }
        if let Some(ms) = parse_timestamp_utc_ms(&composed) {
            return Some(ms);
        }
    }

    if !has_frac
        && let Some(ss) = clean_subsec
        && clean_offset.is_none()
        && let Some(idx) = base
            .get(19..)
            .and_then(|t| t.find(['Z', 'z', '+', '-']))
            .map(|i| 19 + i)
    {
        let composed = format!("{}.{}{}", &base[..idx], ss, &base[idx..]);
        if let Some(ms) = parse_timestamp_utc_ms(&composed) {
            return Some(ms);
        }
    }

    parse_timestamp_utc_ms(&base).or_else(|| parse_timestamp_utc_ms(trimmed))
}

/// Probes a local media file for its `blake3` [`AssetId`], EXIF capture metadata,
/// and 64-bit `dHash`/`pHash` perceptual hashes (when decodable as JPEG/PNG/TIFF).
pub fn probe_media_file(path: &Path, root_dir: Option<&Path>) -> Result<ProbedMediaFile> {
    let meta = std::fs::metadata(path)?;
    let (asset_id, byte_len) = hash_file_blake3(path)?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok());

    let mut fp = CaptureFingerprint {
        original_filename: path.file_name().and_then(|n| n.to_str()).map(str::to_owned),
        ..CaptureFingerprint::default()
    };

    let budget = ResourceBudget {
        max_live_bytes: DEFAULT_MATCH_PROBES_MAX_FILE_BYTES,
        max_total_bytes: DEFAULT_MATCH_PROBES_MAX_FILE_BYTES * 2,
        max_pixels: 25_000_000,
        ..ResourceBudget::default()
    };

    // Bounded header sniff + zero-pixel EXIF probe via FileSource.
    let mut header = [0u8; 64];
    let header_n = File::open(path)
        .and_then(|mut f| f.read(&mut header))
        .unwrap_or(0);
    let container_kind = sniff_container(&header[..header_n]);
    let format = format_from_path_or_sniff(path, container_kind);

    if let Ok(source) = FileSource::open(path) {
        let opts = MetadataProbeOptions {
            exif: true,
            icc: false,
            xmp: false,
        };
        if let Ok(cm) = probe_container_metadata(&source, opts, &budget)
            && let Some(exif) = cm.exif
        {
            fp.camera_make = exif.make;
            fp.camera_model = exif.model;
            fp.camera_serial = exif.serial_number;
            if let Some(ref ct) = exif.capture_time {
                fp.capture_time_utc = parse_exif_capture_timestamp_ms(
                    ct,
                    exif.subsec_time.as_deref(),
                    exif.offset_time.as_deref(),
                );
            }
        }
    }

    // Best-effort pixel perceptual hash for supported containers under bounded memory.
    if matches!(
        container_kind,
        ContainerKind::Jpeg | ContainerKind::Png | ContainerKind::Tiff
    ) && byte_len <= DEFAULT_MATCH_PROBES_MAX_FILE_BYTES
        && let Ok(bytes) = std::fs::read(path)
        && let Some(decoded) = decode_raster_for_hash(&bytes, container_kind, &budget)
    {
        fp.pixel_width = Some(decoded.spec.width);
        fp.pixel_height = Some(decoded.spec.height);
        if let Some((dhash, phash)) = compute_hashes_from_decoded(&decoded) {
            fp.dhash_64 = Some(dhash);
            fp.phash_64 = Some(phash);
        }
    }

    // Probe optional paired `.xmp` sidecar on disk for DocumentID/OriginalDocumentID & capture time.
    let mut sidecar_rel_path = None;
    let mut sidecar_blake3 = None;
    if let Some(base_root) = root_dir
        && let (Ok(abs_file), Ok(abs_root)) =
            (std::path::absolute(path), std::path::absolute(base_root))
        && let Ok(rel) = abs_file.strip_prefix(&abs_root)
        && let Ok(rel_norm) = sanitize_rel_path(&rel.to_string_lossy())
    {
        for naming in [xmp::SidecarNaming::FileWithExt, xmp::SidecarNaming::Stem] {
            if let Ok(sc_rel) = xmp::sidecar_rel_path(&rel_norm, naming) {
                let sc_disk = abs_root.join(sc_rel.as_str());
                if sc_disk.is_file() {
                    if let Ok((sc_id, _)) = hash_file_blake3(&sc_disk) {
                        sidecar_blake3 = Some(sc_id);
                    }
                    sidecar_rel_path = Some(sc_rel);
                    if let Ok(sc) = XmpSidecar::read_file(&sc_disk) {
                        enrich_fingerprint_from_xmp(&mut fp, &sc);
                    }
                    break;
                }
            }
        }
    }

    fp.sanitize();

    Ok(ProbedMediaFile {
        asset_id,
        byte_len,
        mtime_ns,
        format,
        fingerprint: fp,
        sidecar_rel_path,
        sidecar_blake3,
    })
}

/// Enriches `fp` with any missing capture metadata or `xmpMM:DocumentID`/`OriginalDocumentID`
/// present in an [`XmpSidecar`].
pub fn enrich_fingerprint_from_xmp(fp: &mut CaptureFingerprint, sidecar: &XmpSidecar) {
    if fp.capture_time_utc.is_none()
        && let Some(ref ct) = sidecar.metadata.capture_time
    {
        fp.set_capture_time_str(ct);
    }
    if fp.camera_make.is_none() {
        fp.camera_make.clone_from(&sidecar.metadata.camera_make);
    }
    if fp.camera_model.is_none() {
        fp.camera_model.clone_from(&sidecar.metadata.camera_model);
    }
    if fp.xmp_document_id.is_none() {
        fp.xmp_document_id = foreign_scalar_value(sidecar, NS_XMP_MM, "DocumentID");
    }
    if fp.xmp_original_document_id.is_none() {
        fp.xmp_original_document_id =
            foreign_scalar_value(sidecar, NS_XMP_MM, "OriginalDocumentID");
    }
    for attr in &sidecar.foreign_attrs {
        let trimmed = attr.value.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_doc_id = attr.local_name.eq_ignore_ascii_case("DocumentID")
            && attr
                .prefix
                .as_deref()
                .is_none_or(|p| p.eq_ignore_ascii_case("xmpMM"));
        let is_orig_doc_id = attr.local_name.eq_ignore_ascii_case("OriginalDocumentID")
            && attr
                .prefix
                .as_deref()
                .is_none_or(|p| p.eq_ignore_ascii_case("xmpMM"));
        if is_doc_id && fp.xmp_document_id.is_none() {
            fp.xmp_document_id = Some(trimmed.to_owned());
        } else if is_orig_doc_id && fp.xmp_original_document_id.is_none() {
            fp.xmp_original_document_id = Some(trimmed.to_owned());
        }
    }
    fp.sanitize();
}

/// Derives the effective [`CaptureFingerprint`] for an existing catalog [`Asset`], falling
/// back to `asset.metadata`, `asset.pair_key`, and `asset.locations` when `asset.fingerprint`
/// omits fields.
pub fn effective_asset_fingerprint(asset: &Asset) -> CaptureFingerprint {
    let mut fp = asset.fingerprint.clone();
    if fp.original_filename.is_none()
        && let Some(loc) = asset.locations.first()
    {
        let fname = loc.rel_path.file_name();
        if !fname.is_empty() {
            fp.original_filename = Some(fname.to_owned());
        }
    }
    if fp.capture_time_utc.is_none()
        && let Some(ref ct) = asset.metadata.capture_time
    {
        fp.set_capture_time_str(ct);
    }
    if fp.camera_make.is_none() {
        fp.camera_make.clone_from(&asset.metadata.camera_make);
    }
    if fp.camera_model.is_none() {
        fp.camera_model.clone_from(&asset.metadata.camera_model);
    }
    if fp.camera_serial.is_none()
        && let Some(ref pk) = asset.pair_key
    {
        fp.camera_serial.clone_from(&pk.camera_serial);
    }
    fp
}

fn non_empty_eq_ci(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.map(str::trim), b.map(str::trim)) {
        (Some(x), Some(y)) if !x.is_empty() && !y.is_empty() => x.eq_ignore_ascii_case(y),
        _ => false,
    }
}

fn has_informative_hashes(fp: &CaptureFingerprint) -> bool {
    let d_ok = fp.dhash_64.is_some_and(|h| h != 0 && h != u64::MAX);
    let p_ok = fp.phash_64.is_some_and(|h| h != 0 && h != u64::MAX);
    d_ok || p_ok
}

fn best_perceptual_distance(
    dhash_distance: Option<u32>,
    phash_distance: Option<u32>,
) -> Option<u32> {
    match (dhash_distance, phash_distance) {
        (Some(d), Some(p)) => Some(d.max(p)),
        (Some(d), None) => Some(d),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    }
}

/// Scores an incoming [`CaptureFingerprint`] against a single existing [`Asset`].
pub fn score_candidate(
    incoming: &CaptureFingerprint,
    asset: &Asset,
    opts: MatchOptions,
) -> Option<MatchCandidate> {
    let target = effective_asset_fingerprint(asset);
    let mut score = 0.0f32;
    let mut reasons = Vec::new();
    let mut strong_id_match = false;

    if non_empty_eq_ci(
        incoming.xmp_document_id.as_deref(),
        target.xmp_document_id.as_deref(),
    ) || non_empty_eq_ci(
        incoming.xmp_original_document_id.as_deref(),
        target.xmp_original_document_id.as_deref(),
    ) || non_empty_eq_ci(
        incoming.xmp_document_id.as_deref(),
        target.xmp_original_document_id.as_deref(),
    ) || non_empty_eq_ci(
        incoming.xmp_original_document_id.as_deref(),
        target.xmp_document_id.as_deref(),
    ) {
        score += 0.72;
        strong_id_match = true;
        reasons.push("matched xmpMM DocumentID".to_owned());
    }

    if non_empty_eq_ci(
        incoming.external_id.as_deref(),
        target.external_id.as_deref(),
    ) {
        score += 0.70;
        strong_id_match = true;
        reasons.push("matched foreign catalog external_id".to_owned());
    }

    let dhash_distance = match (incoming.dhash_64, target.dhash_64) {
        (Some(a), Some(b)) => Some(hamming_distance(a, b)),
        _ => None,
    };
    let phash_distance = match (incoming.phash_64, target.phash_64) {
        (Some(a), Some(b)) => Some(hamming_distance(a, b)),
        _ => None,
    };
    let perceptual_informative =
        has_informative_hashes(incoming) && has_informative_hashes(&target);
    let best_perceptual_dist = best_perceptual_distance(dhash_distance, phash_distance);

    if perceptual_informative && let Some(dist) = best_perceptual_dist {
        if dist <= opts.max_hamming {
            if dist <= 2 {
                score += 0.65;
                reasons.push(format!("near-identical perceptual hash (hamming={dist})"));
            } else if dist <= 4 {
                score += 0.58;
                reasons.push(format!("strong perceptual hash match (hamming={dist})"));
            } else {
                score += 0.42;
                reasons.push(format!("perceptual hash within threshold (hamming={dist})"));
            }
        } else if dist <= opts.max_hamming.saturating_add(4) {
            score += 0.22;
            reasons.push(format!("fuzzy perceptual hash (hamming={dist})"));
        }
    }

    let mut time_conflict = false;
    let tol_ms = u64::try_from(opts.capture_time_tolerance_ms.max(0)).unwrap_or(0);
    if let (Some(t1), Some(t2)) = (incoming.capture_time_utc, target.capture_time_utc) {
        let delta = t1.abs_diff(t2);
        if delta <= tol_ms.min(1_000) {
            score += 0.28;
            reasons.push(format!("exact capture timestamp (Δ={delta}ms)"));
        } else if delta <= tol_ms {
            score += 0.24;
            reasons.push(format!("capture timestamp within tolerance (Δ={delta}ms)"));
        } else if delta <= FUZZY_CAPTURE_TIME_TOLERANCE_MS as u64 {
            score += 0.08;
            reasons.push(format!("nearby capture timestamp (Δ={delta}ms)"));
        } else {
            time_conflict = true;
            if !strong_id_match {
                score -= 0.45;
                reasons.push(format!("capture timestamp conflict (Δ={delta}ms)"));
            }
        }
    }

    match (incoming.normalized_filename(), target.normalized_filename()) {
        (Some(n1), Some(n2)) if n1 == n2 => {
            score += 0.22;
            reasons.push(format!("exact filename '{n1}'"));
        }
        _ => {
            if let (Some(s1), Some(s2)) = (incoming.normalized_stem(), target.normalized_stem())
                && s1 == s2
            {
                score += 0.16;
                reasons.push(format!("matching filename stem '{s1}'"));
            }
        }
    }

    let mut camera_conflict = false;
    if let (Some(m1), Some(m2)) = (
        incoming.normalized_camera_model(),
        target.normalized_camera_model(),
    ) {
        if m1 == m2 {
            score += 0.10;
            reasons.push(format!("camera model '{m1}'"));
        } else {
            camera_conflict = true;
            if !strong_id_match {
                score -= 0.25;
                reasons.push(format!("camera model mismatch ('{m1}' vs '{m2}')"));
            }
        }
    }

    if non_empty_eq_ci(
        incoming.camera_serial.as_deref(),
        target.camera_serial.as_deref(),
    ) {
        score += 0.15;
        reasons.push("matched camera serial".to_owned());
    }

    if (time_conflict || camera_conflict) && !strong_id_match {
        return None;
    }

    let clamped = score.clamp(0.0, 1.0);
    if clamped < 0.38 || reasons.is_empty() {
        return None;
    }

    Some(MatchCandidate {
        asset_id: asset.id,
        is_surrogate: asset.is_surrogate,
        confidence: clamped,
        reasons,
        dhash_distance,
        phash_distance,
        strong_id_match,
    })
}

fn stem_variant_ok(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(sa), Some(sb)) = (a, b) else {
        return false;
    };
    if sa == sb {
        return true;
    }
    let is_prefixed_variant = |longer: &str, shorter: &str| {
        longer
            .strip_prefix(shorter)
            .is_some_and(|rest| rest.starts_with('_') || rest.starts_with('-'))
    };
    is_prefixed_variant(sa, sb) || is_prefixed_variant(sb, sa)
}

fn candidate_qualifies_tier2(
    cand: &MatchCandidate,
    incoming: &CaptureFingerprint,
    target: &Asset,
    opts: MatchOptions,
) -> bool {
    if cand.strong_id_match && cand.confidence >= 0.70 {
        return true;
    }
    let target_fp = effective_asset_fingerprint(target);
    let best_dist = best_perceptual_distance(cand.dhash_distance, cand.phash_distance);
    let perceptual_informative =
        has_informative_hashes(incoming) && has_informative_hashes(&target_fp);
    let tol_ms = u64::try_from(opts.capture_time_tolerance_ms.max(0)).unwrap_or(0);
    let time_ok = match (incoming.capture_time_utc, target_fp.capture_time_utc) {
        (Some(a), Some(b)) => a.abs_diff(b) <= tol_ms,
        _ => false,
    };
    let inc_stem = incoming.normalized_stem();
    let tgt_stem = target_fp.normalized_stem();
    let name_ok = match (&inc_stem, &tgt_stem) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };
    let stem_or_variant = stem_variant_ok(inc_stem.as_deref(), tgt_stem.as_deref());

    if let Some(dist) = best_dist {
        if dist > opts.max_hamming {
            return false;
        }
        if !perceptual_informative {
            return false;
        }
        if target.is_surrogate {
            return (cand.confidence >= 0.65 && (stem_or_variant || time_ok))
                || ((time_ok || name_ok) && cand.confidence >= 0.58);
        }
        return stem_or_variant && cand.confidence >= 0.65;
    }

    // Surrogate recovery without perceptual pixels (e.g. offline .lrcat row matched to RAW/DNG on disk):
    target.is_surrogate && time_ok && name_ok && cand.confidence >= 0.44
}

/// Runs the 3-tier matching engine for an incoming file (`incoming_id`, `incoming_fp`) against
/// all active assets in `state`.
pub fn match_fingerprint_against_state(
    state: &CatalogState,
    incoming_id: AssetId,
    incoming_fp: &CaptureFingerprint,
    opts: MatchOptions,
) -> MatchOutcome {
    let resolved_in = state.resolve_alias_id(incoming_id);
    if state.get_asset(resolved_in).is_some() {
        return MatchOutcome::ExactBlake3 {
            asset_id: resolved_in,
        };
    }

    let active = state.active_assets();
    let mut scored: Vec<(MatchCandidate, &Asset)> = active
        .iter()
        .filter_map(|a| score_candidate(incoming_fp, a, opts).map(|c| (c, a)))
        .collect();

    if scored.is_empty() {
        return MatchOutcome::NoMatch;
    }

    scored.sort_by(|a, b| {
        b.0.confidence
            .total_cmp(&a.0.confidence)
            .then_with(|| AssetKey(a.0.asset_id).cmp(&AssetKey(b.0.asset_id)))
    });

    let (top, top_asset) = &scored[0];
    let runner_up_close = scored.get(1).is_some_and(|(sec, sec_asset)| {
        (top.confidence - sec.confidence) < 0.15
            || candidate_qualifies_tier2(sec, incoming_fp, sec_asset, opts)
    });

    if !runner_up_close && candidate_qualifies_tier2(top, incoming_fp, top_asset, opts) {
        return MatchOutcome::AutoMatch {
            candidate: top.clone(),
        };
    }

    let candidates: Vec<MatchCandidate> = scored
        .into_iter()
        .take(MAX_SUGGESTIONS_PER_ITEM)
        .map(|(c, _)| c)
        .collect();
    MatchOutcome::Suggested { candidates }
}

fn next_clock_for_state(state: &CatalogState, actor_id: &crate::model::ActorId) -> (HlcClock, i64) {
    let now_ms = now_unix_ms();
    let max_wall = state
        .actor_watermarks
        .values()
        .map(|t| t.wall_ms)
        .max()
        .unwrap_or(0)
        .max(now_ms);
    let mut clock = HlcClock::new(actor_id.clone(), max_wall);
    for wm in state.actor_watermarks.values() {
        clock.receive(max_wall, wm);
    }
    (clock, max_wall)
}

pub(crate) fn missing_fingerprint_fields(
    existing: &CaptureFingerprint,
    incoming: &CaptureFingerprint,
) -> CaptureFingerprint {
    let mut out = CaptureFingerprint::default();
    if existing.original_filename.is_none() {
        out.original_filename
            .clone_from(&incoming.original_filename);
    }
    if existing.capture_time_utc.is_none() {
        out.capture_time_utc = incoming.capture_time_utc;
    }
    if existing.camera_make.is_none() {
        out.camera_make.clone_from(&incoming.camera_make);
    }
    if existing.camera_model.is_none() {
        out.camera_model.clone_from(&incoming.camera_model);
    }
    if existing.camera_serial.is_none() {
        out.camera_serial.clone_from(&incoming.camera_serial);
    }
    if existing.pixel_width.is_none() {
        out.pixel_width = incoming.pixel_width;
    }
    if existing.pixel_height.is_none() {
        out.pixel_height = incoming.pixel_height;
    }
    if existing.xmp_document_id.is_none() {
        out.xmp_document_id.clone_from(&incoming.xmp_document_id);
    }
    if existing.xmp_original_document_id.is_none() {
        out.xmp_original_document_id
            .clone_from(&incoming.xmp_original_document_id);
    }
    if existing.external_id.is_none() {
        out.external_id.clone_from(&incoming.external_id);
    }
    if existing.dhash_64.is_none() {
        out.dhash_64 = incoming.dhash_64;
    }
    if existing.phash_64.is_none() {
        out.phash_64 = incoming.phash_64;
    }
    out.sanitize();
    out
}

/// Returns `true` for hidden files, `.xmp` sidecars, and catalog database files ignored during folder ingest.
pub fn is_ignored_media_filename(name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xmp")
        || lower.ends_with(".lrcat")
        || lower.ends_with(".lrcat-wal")
        || lower.ends_with(".lrcat-shm")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite3")
        || lower.ends_with(".ndjson")
        || lower.ends_with(".cat.json")
        || lower.ends_with(".db")
        || lower.ends_with(".db-wal")
        || lower.ends_with(".db-shm")
}

fn collect_media_paths(inputs: &[PathBuf]) -> Result<Vec<(PathBuf, Option<PathBuf>)>> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_file() {
            out.push((p.clone(), None));
        } else if p.is_dir() {
            let root = p.clone();
            let it = WalkDir::new(p)
                .follow_links(false)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let hidden = e.file_name().to_str().is_some_and(|n| n.starts_with('.'));
                    !hidden
                });
            for entry in it {
                let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
                if entry.file_type().is_file() {
                    let fp = entry.path();
                    let name = fp.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if is_ignored_media_filename(name) {
                        continue;
                    }
                    out.push((fp.to_path_buf(), Some(root.clone())));
                }
            }
        } else {
            return Err(CatalogError::NotFound(format!(
                "ingest path '{}' does not exist",
                p.display()
            )));
        }
    }
    Ok(out)
}

fn resolve_endpoint_and_rel(
    file_path: &Path,
    explicit_root: Option<&Path>,
    explicit_ep: Option<&EndpointUri>,
) -> Result<(EndpointUri, RelPath, Option<PathBuf>)> {
    let abs_file = std::path::absolute(file_path)
        .map_err(|e| CatalogError::Io(format!("resolve path '{}': {e}", file_path.display())))?;
    let root = match explicit_root {
        Some(r) => std::path::absolute(r)
            .map_err(|e| CatalogError::Io(format!("resolve root '{}': {e}", r.display())))?,
        None => abs_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
    };
    let stripped = abs_file.strip_prefix(&root).map_err(|_| {
        CatalogError::InvalidPath(format!(
            "file '{}' is outside root_dir '{}'",
            abs_file.display(),
            root.display()
        ))
    })?;
    let rel = sanitize_rel_path(&stripped.to_string_lossy())?;
    let ep = match explicit_ep {
        Some(e) => e.clone(),
        None => dir_endpoint_uri(&root)?,
    };
    Ok((ep, rel, Some(root)))
}

/// Incrementally ingests local files or directories into `state`, applying 3-tier matching,
/// automatic offline surrogate promotion, capture fingerprint extraction, and Tier 3 link
/// suggestion emission. Returns the emitted [`CatalogEvent`]s alongside an [`IngestReport`].
pub fn ingest_paths_into_state(
    state: &mut CatalogState,
    actor_id: &crate::model::ActorId,
    paths: &[PathBuf],
    opts: &IngestOptions,
) -> Result<(Vec<CatalogEvent>, IngestReport)> {
    let files = collect_media_paths(paths)?;
    let mut working = state.clone();
    let (mut clock, now_ms) = next_clock_for_state(&working, actor_id);
    let mut events = Vec::new();
    let mut report = IngestReport::default();

    let mut emit_op = |st: &mut CatalogState, op: CatalogOp| -> Result<()> {
        let ev = make_event(&mut clock, now_ms, op)?;
        st.apply_event(&ev)?;
        events.push(ev);
        Ok(())
    };

    for (file_path, dir_root) in files {
        let effective_root = opts.root_dir.as_deref().or(dir_root.as_deref());
        let (ep, rel_path, probed_root) =
            resolve_endpoint_and_rel(&file_path, effective_root, opts.endpoint_uri.as_ref())?;
        let probed = match probe_media_file(&file_path, probed_root.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                report
                    .warnings
                    .push(format!("skipped '{}': {e}", file_path.display()));
                continue;
            }
        };
        report.files_scanned += 1;

        let binding = LocationBinding {
            endpoint_uri: ep,
            rel_path: rel_path.clone(),
            role: opts.role,
            present: true,
            byte_len: Some(probed.byte_len),
            mtime_ns: probed.mtime_ns,
            sidecar_path: probed.sidecar_rel_path.clone(),
            sidecar_blake3: probed.sidecar_blake3,
        };

        let outcome = match_fingerprint_against_state(
            &working,
            probed.asset_id,
            &probed.fingerprint,
            opts.match_opts,
        );

        match outcome {
            MatchOutcome::ExactBlake3 { asset_id } => {
                report.exact_matches += 1;
                let existing = working.get_asset(asset_id);
                let was_surrogate = existing.as_ref().is_some_and(|a| a.is_surrogate);
                emit_op(
                    &mut working,
                    CatalogOp::UpsertLocation { asset_id, binding },
                )?;
                let fp_delta = if opts.role.is_original_tier() && was_surrogate {
                    probed.fingerprint.clone()
                } else if let Some(ref ex) = existing {
                    missing_fingerprint_fields(&ex.fingerprint, &probed.fingerprint)
                } else {
                    probed.fingerprint.clone()
                };
                if !fp_delta.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id,
                            fingerprint: fp_delta,
                        },
                    )?;
                }
                if opts.role.is_original_tier() && was_surrogate {
                    emit_op(
                        &mut working,
                        CatalogOp::SetAssetSurrogate {
                            asset_id,
                            is_surrogate: false,
                        },
                    )?;
                }
                report.items.push(IngestItemReport {
                    rel_path: rel_path.to_string(),
                    incoming_asset_id: probed.asset_id,
                    target_asset_id: asset_id,
                    action: IngestActionKind::AttachedExact,
                    suggestion_ids: Vec::new(),
                    rationale: Some("exact blake3 match".to_owned()),
                });
            }
            MatchOutcome::AutoMatch { candidate } => {
                let rationale = truncate_clean_text(&candidate.reasons.join("; "), 1024);
                let suppress_distinct_original_autolink = !candidate.is_surrogate
                    && opts.role.is_original_tier()
                    && !candidate.strong_id_match
                    && working
                        .get_asset(candidate.asset_id)
                        .is_some_and(|a| a.has_present_original());

                if suppress_distinct_original_autolink {
                    if opts.create_new_on_ambiguous {
                        report.assets_created += 1;
                        emit_op(
                            &mut working,
                            CatalogOp::UpsertAsset {
                                asset_id: probed.asset_id,
                                byte_len: Some(probed.byte_len),
                                format: probed.format.clone(),
                                pair_key: None,
                            },
                        )?;
                        emit_op(
                            &mut working,
                            CatalogOp::UpsertLocation {
                                asset_id: probed.asset_id,
                                binding: binding.clone(),
                            },
                        )?;
                        if !probed.fingerprint.is_empty() {
                            emit_op(
                                &mut working,
                                CatalogOp::SetCaptureFingerprint {
                                    asset_id: probed.asset_id,
                                    fingerprint: probed.fingerprint.clone(),
                                },
                            )?;
                        }
                    }
                    let sid = LinkSuggestion::deterministic_id(
                        LinkActionKind::AttachLocation,
                        candidate.asset_id,
                        probed.asset_id,
                        &binding,
                    );
                    let mut emitted_ids = Vec::new();
                    if working.get_link_suggestion(&sid).is_none() {
                        let suggestion = LinkSuggestion {
                            id: sid.clone(),
                            action: LinkActionKind::AttachLocation,
                            target_asset_id: candidate.asset_id,
                            incoming_asset_id: probed.asset_id,
                            incoming_location: binding.clone(),
                            incoming_fingerprint: probed.fingerprint.clone(),
                            confidence: candidate.confidence,
                            rationale: rationale.clone(),
                            status: LinkSuggestionStatus::Pending,
                        };
                        emit_op(
                            &mut working,
                            CatalogOp::ProposeLinkSuggestion { suggestion },
                        )?;
                        report.suggestions_created += 1;
                        emitted_ids.push(sid);
                    }
                    report.items.push(IngestItemReport {
                        rel_path: rel_path.to_string(),
                        incoming_asset_id: probed.asset_id,
                        target_asset_id: probed.asset_id,
                        action: IngestActionKind::SuggestedLink,
                        suggestion_ids: emitted_ids,
                        rationale: Some(format!(
                            "distinct-blake3 original guarded to suggestion: {rationale}"
                        )),
                    });
                } else if candidate.is_surrogate && opts.role.is_original_tier() {
                    report.surrogates_promoted += 1;
                    let promo_reason =
                        truncate_clean_text(&format!("auto-promoted via {rationale}"), 512);
                    emit_op(
                        &mut working,
                        CatalogOp::PromoteAsset {
                            from_id: candidate.asset_id,
                            to_id: probed.asset_id,
                            reason: (!promo_reason.is_empty()).then_some(promo_reason),
                        },
                    )?;
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertAsset {
                            asset_id: probed.asset_id,
                            byte_len: Some(probed.byte_len),
                            format: probed.format.clone(),
                            pair_key: None,
                        },
                    )?;
                    emit_op(
                        &mut working,
                        CatalogOp::SetAssetSurrogate {
                            asset_id: probed.asset_id,
                            is_surrogate: false,
                        },
                    )?;
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertLocation {
                            asset_id: probed.asset_id,
                            binding,
                        },
                    )?;
                    if !probed.fingerprint.is_empty() {
                        emit_op(
                            &mut working,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: probed.asset_id,
                                fingerprint: probed.fingerprint.clone(),
                            },
                        )?;
                    }
                    report.items.push(IngestItemReport {
                        rel_path: rel_path.to_string(),
                        incoming_asset_id: probed.asset_id,
                        target_asset_id: probed.asset_id,
                        action: IngestActionKind::PromotedSurrogate,
                        suggestion_ids: Vec::new(),
                        rationale: Some(rationale),
                    });
                } else {
                    report.auto_linked += 1;
                    let existing_fp = working.get_asset(candidate.asset_id).map(|a| a.fingerprint);
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertLocation {
                            asset_id: candidate.asset_id,
                            binding,
                        },
                    )?;
                    let fp_delta = match existing_fp {
                        Some(ref ex) => missing_fingerprint_fields(ex, &probed.fingerprint),
                        None => probed.fingerprint.clone(),
                    };
                    if !fp_delta.is_empty() {
                        emit_op(
                            &mut working,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: candidate.asset_id,
                                fingerprint: fp_delta,
                            },
                        )?;
                    }
                    report.items.push(IngestItemReport {
                        rel_path: rel_path.to_string(),
                        incoming_asset_id: probed.asset_id,
                        target_asset_id: candidate.asset_id,
                        action: IngestActionKind::AutoLinkedLocation,
                        suggestion_ids: Vec::new(),
                        rationale: Some(rationale),
                    });
                }
            }
            MatchOutcome::Suggested { candidates } => {
                if opts.create_new_on_ambiguous {
                    report.assets_created += 1;
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertAsset {
                            asset_id: probed.asset_id,
                            byte_len: Some(probed.byte_len),
                            format: probed.format.clone(),
                            pair_key: None,
                        },
                    )?;
                    if opts.role.is_preview_tier() {
                        emit_op(
                            &mut working,
                            CatalogOp::SetAssetSurrogate {
                                asset_id: probed.asset_id,
                                is_surrogate: true,
                            },
                        )?;
                    }
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertLocation {
                            asset_id: probed.asset_id,
                            binding: binding.clone(),
                        },
                    )?;
                    if !probed.fingerprint.is_empty() {
                        emit_op(
                            &mut working,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: probed.asset_id,
                                fingerprint: probed.fingerprint.clone(),
                            },
                        )?;
                    }
                }

                let mut emitted_ids = Vec::new();
                for cand in &candidates {
                    let action_kind = if cand.is_surrogate && opts.role.is_original_tier() {
                        LinkActionKind::PromoteSurrogate
                    } else {
                        LinkActionKind::AttachLocation
                    };
                    let sid = LinkSuggestion::deterministic_id(
                        action_kind,
                        cand.asset_id,
                        probed.asset_id,
                        &binding,
                    );
                    if working.get_link_suggestion(&sid).is_some() {
                        continue;
                    }
                    let suggestion = LinkSuggestion {
                        id: sid.clone(),
                        action: action_kind,
                        target_asset_id: cand.asset_id,
                        incoming_asset_id: probed.asset_id,
                        incoming_location: binding.clone(),
                        incoming_fingerprint: probed.fingerprint.clone(),
                        confidence: cand.confidence,
                        rationale: truncate_clean_text(&cand.reasons.join("; "), 1024),
                        status: LinkSuggestionStatus::Pending,
                    };
                    emit_op(
                        &mut working,
                        CatalogOp::ProposeLinkSuggestion { suggestion },
                    )?;
                    report.suggestions_created += 1;
                    emitted_ids.push(sid);
                }

                report.items.push(IngestItemReport {
                    rel_path: rel_path.to_string(),
                    incoming_asset_id: probed.asset_id,
                    target_asset_id: probed.asset_id,
                    action: IngestActionKind::SuggestedLink,
                    suggestion_ids: emitted_ids,
                    rationale: candidates
                        .first()
                        .map(|c| format!("ambiguous/fuzzy: {}", c.reasons.join("; "))),
                });
            }
            MatchOutcome::NoMatch => {
                report.assets_created += 1;
                emit_op(
                    &mut working,
                    CatalogOp::UpsertAsset {
                        asset_id: probed.asset_id,
                        byte_len: Some(probed.byte_len),
                        format: probed.format.clone(),
                        pair_key: None,
                    },
                )?;
                if opts.role.is_preview_tier() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetAssetSurrogate {
                            asset_id: probed.asset_id,
                            is_surrogate: true,
                        },
                    )?;
                }
                emit_op(
                    &mut working,
                    CatalogOp::UpsertLocation {
                        asset_id: probed.asset_id,
                        binding,
                    },
                )?;
                if !probed.fingerprint.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id: probed.asset_id,
                            fingerprint: probed.fingerprint.clone(),
                        },
                    )?;
                }
                report.items.push(IngestItemReport {
                    rel_path: rel_path.to_string(),
                    incoming_asset_id: probed.asset_id,
                    target_asset_id: probed.asset_id,
                    action: IngestActionKind::CreatedAsset,
                    suggestion_ids: Vec::new(),
                    rationale: None,
                });
            }
        }
    }

    if !opts.dry_run {
        *state = working;
    }
    Ok((events, report))
}

/// Scans `search_roots` for files matching offline/missing bindings or offline surrogates in
/// `state`, relinking moved volumes and auto-promoting surrogates via the 3-tier matcher.
pub fn relink_catalog_paths(
    state: &mut CatalogState,
    actor_id: &crate::model::ActorId,
    search_roots: &[PathBuf],
    opts: &RelinkOptions,
) -> Result<(Vec<CatalogEvent>, IngestReport)> {
    let files = collect_media_paths(search_roots)?;
    let mut working = state.clone();
    let (mut clock, now_ms) = next_clock_for_state(&working, actor_id);
    let mut events = Vec::new();
    let mut report = IngestReport::default();

    let mut emit_op = |st: &mut CatalogState, op: CatalogOp| -> Result<()> {
        let ev = make_event(&mut clock, now_ms, op)?;
        st.apply_event(&ev)?;
        events.push(ev);
        Ok(())
    };

    // Only keep assets that are surrogates, offline (no present original), or have any missing (`present == false`) binding.
    let mut needs_relink_set: std::collections::BTreeSet<AssetKey> = working
        .active_assets()
        .into_iter()
        .filter(|a| {
            a.is_surrogate
                || a.is_offline()
                || a.locations.is_empty()
                || a.locations.iter().any(|l| !l.present)
        })
        .map(|a| AssetKey(a.id))
        .collect();

    if needs_relink_set.is_empty() {
        return Ok((events, report));
    }

    for (file_path, dir_root) in files {
        let (ep, rel_path, probed_root) =
            resolve_endpoint_and_rel(&file_path, dir_root.as_deref(), None)?;
        let probed = match probe_media_file(&file_path, probed_root.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                report
                    .warnings
                    .push(format!("skipped '{}': {e}", file_path.display()));
                continue;
            }
        };
        report.files_scanned += 1;

        let binding = LocationBinding {
            endpoint_uri: ep,
            rel_path: rel_path.clone(),
            role: opts.role,
            present: true,
            byte_len: Some(probed.byte_len),
            mtime_ns: probed.mtime_ns,
            sidecar_path: probed.sidecar_rel_path.clone(),
            sidecar_blake3: probed.sidecar_blake3,
        };

        // Tier 1: exact blake3 match onto an asset needing relink.
        let resolved_in = working.resolve_alias_id(probed.asset_id);
        if needs_relink_set.contains(&AssetKey(resolved_in)) {
            report.exact_matches += 1;
            report.relinked_locations += 1;
            let existing = working.get_asset(resolved_in);
            let was_surrogate = existing.as_ref().is_some_and(|a| a.is_surrogate);
            if opts.replace_missing
                && let Some(ref ex) = existing
            {
                for old_loc in ex.locations.iter().filter(|l| {
                    !l.present && l.role.is_original_tier() == opts.role.is_original_tier()
                }) {
                    emit_op(
                        &mut working,
                        CatalogOp::RemoveLocation {
                            asset_id: resolved_in,
                            key: old_loc.key(),
                        },
                    )?;
                }
            }
            emit_op(
                &mut working,
                CatalogOp::UpsertLocation {
                    asset_id: resolved_in,
                    binding,
                },
            )?;
            if was_surrogate && opts.role.is_original_tier() {
                emit_op(
                    &mut working,
                    CatalogOp::SetAssetSurrogate {
                        asset_id: resolved_in,
                        is_surrogate: false,
                    },
                )?;
            }
            if let Some(updated) = working.get_asset(resolved_in)
                && !updated.is_surrogate
                && !updated.is_offline()
                && updated.locations.iter().all(|l| l.present)
            {
                needs_relink_set.remove(&AssetKey(resolved_in));
            }
            report.items.push(IngestItemReport {
                rel_path: rel_path.to_string(),
                incoming_asset_id: probed.asset_id,
                target_asset_id: resolved_in,
                action: IngestActionKind::RelinkedLocation,
                suggestion_ids: Vec::new(),
                rationale: Some("exact blake3 relink".to_owned()),
            });
            continue;
        }

        // Skip files already bound verbatim in the full catalog if not needing relink.
        if working.get_asset(resolved_in).is_some() {
            continue;
        }

        // Match against full `working` state so already-online assets compete against offline ones.
        match match_fingerprint_against_state(
            &working,
            probed.asset_id,
            &probed.fingerprint,
            opts.match_opts,
        ) {
            MatchOutcome::AutoMatch { candidate } => {
                let target_id = working.resolve_alias_id(candidate.asset_id);
                if !needs_relink_set.contains(&AssetKey(target_id)) {
                    continue;
                }
                let rationale = truncate_clean_text(&candidate.reasons.join("; "), 1024);
                if opts.replace_missing
                    && let Some(existing) = working.get_asset(target_id)
                {
                    for old_loc in existing.locations.iter().filter(|l| {
                        !l.present && l.role.is_original_tier() == opts.role.is_original_tier()
                    }) {
                        emit_op(
                            &mut working,
                            CatalogOp::RemoveLocation {
                                asset_id: target_id,
                                key: old_loc.key(),
                            },
                        )?;
                    }
                }
                if candidate.is_surrogate && opts.role.is_original_tier() {
                    report.surrogates_promoted += 1;
                    report.relinked_locations += 1;
                    let promo_reason =
                        truncate_clean_text(&format!("relinked & promoted via {rationale}"), 512);
                    emit_op(
                        &mut working,
                        CatalogOp::PromoteAsset {
                            from_id: target_id,
                            to_id: probed.asset_id,
                            reason: (!promo_reason.is_empty()).then_some(promo_reason),
                        },
                    )?;
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertAsset {
                            asset_id: probed.asset_id,
                            byte_len: Some(probed.byte_len),
                            format: probed.format.clone(),
                            pair_key: None,
                        },
                    )?;
                    emit_op(
                        &mut working,
                        CatalogOp::SetAssetSurrogate {
                            asset_id: probed.asset_id,
                            is_surrogate: false,
                        },
                    )?;
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertLocation {
                            asset_id: probed.asset_id,
                            binding,
                        },
                    )?;
                    if !probed.fingerprint.is_empty() {
                        emit_op(
                            &mut working,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: probed.asset_id,
                                fingerprint: probed.fingerprint.clone(),
                            },
                        )?;
                    }
                    needs_relink_set.remove(&AssetKey(target_id));
                    report.items.push(IngestItemReport {
                        rel_path: rel_path.to_string(),
                        incoming_asset_id: probed.asset_id,
                        target_asset_id: probed.asset_id,
                        action: IngestActionKind::PromotedSurrogate,
                        suggestion_ids: Vec::new(),
                        rationale: Some(rationale),
                    });
                } else {
                    report.relinked_locations += 1;
                    let existing_fp = working.get_asset(target_id).map(|a| a.fingerprint);
                    emit_op(
                        &mut working,
                        CatalogOp::UpsertLocation {
                            asset_id: target_id,
                            binding,
                        },
                    )?;
                    let fp_delta = match existing_fp {
                        Some(ref ex) => missing_fingerprint_fields(ex, &probed.fingerprint),
                        None => probed.fingerprint.clone(),
                    };
                    if !fp_delta.is_empty() {
                        emit_op(
                            &mut working,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: target_id,
                                fingerprint: fp_delta,
                            },
                        )?;
                    }
                    if let Some(updated) = working.get_asset(target_id)
                        && !updated.is_surrogate
                        && !updated.is_offline()
                        && updated.locations.iter().all(|l| l.present)
                    {
                        needs_relink_set.remove(&AssetKey(target_id));
                    }
                    report.items.push(IngestItemReport {
                        rel_path: rel_path.to_string(),
                        incoming_asset_id: probed.asset_id,
                        target_asset_id: target_id,
                        action: IngestActionKind::RelinkedLocation,
                        suggestion_ids: Vec::new(),
                        rationale: Some(rationale),
                    });
                }
            }
            MatchOutcome::Suggested { candidates } => {
                let mut emitted_ids = Vec::new();
                for cand in &candidates {
                    let target_id = working.resolve_alias_id(cand.asset_id);
                    if !needs_relink_set.contains(&AssetKey(target_id)) {
                        continue;
                    }
                    let action_kind = if cand.is_surrogate && opts.role.is_original_tier() {
                        LinkActionKind::PromoteSurrogate
                    } else {
                        LinkActionKind::AttachLocation
                    };
                    let sid = LinkSuggestion::deterministic_id(
                        action_kind,
                        target_id,
                        probed.asset_id,
                        &binding,
                    );
                    if working.get_link_suggestion(&sid).is_some() {
                        continue;
                    }
                    let suggestion = LinkSuggestion {
                        id: sid.clone(),
                        action: action_kind,
                        target_asset_id: target_id,
                        incoming_asset_id: probed.asset_id,
                        incoming_location: binding.clone(),
                        incoming_fingerprint: probed.fingerprint.clone(),
                        confidence: cand.confidence,
                        rationale: truncate_clean_text(&cand.reasons.join("; "), 1024),
                        status: LinkSuggestionStatus::Pending,
                    };
                    emit_op(
                        &mut working,
                        CatalogOp::ProposeLinkSuggestion { suggestion },
                    )?;
                    report.suggestions_created += 1;
                    emitted_ids.push(sid);
                }
                if !emitted_ids.is_empty() {
                    report.items.push(IngestItemReport {
                        rel_path: rel_path.to_string(),
                        incoming_asset_id: probed.asset_id,
                        target_asset_id: probed.asset_id,
                        action: IngestActionKind::SuggestedLink,
                        suggestion_ids: emitted_ids,
                        rationale: candidates
                            .first()
                            .map(|c| format!("ambiguous/fuzzy: {}", c.reasons.join("; "))),
                    });
                }
            }
            MatchOutcome::ExactBlake3 { .. } | MatchOutcome::NoMatch => {}
        }
    }

    if !opts.dry_run {
        *state = working;
    }
    Ok((events, report))
}

/// Confirms or rejects a pending Tier 3 [`LinkSuggestion`], applying the promotion or location
/// attachment atomically when `confirm == true`.
pub fn resolve_link_suggestion(
    state: &mut CatalogState,
    actor_id: &crate::model::ActorId,
    suggestion_id: &str,
    confirm: bool,
) -> Result<Vec<CatalogEvent>> {
    let sug = state
        .get_link_suggestion(suggestion_id)
        .ok_or_else(|| CatalogError::NotFound(format!("link suggestion '{suggestion_id}'")))?;

    match sug.status {
        LinkSuggestionStatus::Confirmed if confirm => return Ok(Vec::new()),
        LinkSuggestionStatus::Rejected if !confirm => return Ok(Vec::new()),
        LinkSuggestionStatus::Confirmed => {
            return Err(CatalogError::invalid_field(
                "link_suggestion.status",
                format!(
                    "link suggestion '{suggestion_id}' is already confirmed and cannot be rejected"
                ),
            ));
        }
        LinkSuggestionStatus::Rejected => {
            return Err(CatalogError::invalid_field(
                "link_suggestion.status",
                format!(
                    "link suggestion '{suggestion_id}' is already rejected and cannot be confirmed"
                ),
            ));
        }
        LinkSuggestionStatus::Pending => {}
    }

    let mut working = state.clone();
    let (mut clock, now_ms) = next_clock_for_state(&working, actor_id);
    let mut events = Vec::new();
    let mut emit_op = |st: &mut CatalogState, op: CatalogOp| -> Result<()> {
        let ev = make_event(&mut clock, now_ms, op)?;
        st.apply_event(&ev)?;
        events.push(ev);
        Ok(())
    };

    if confirm {
        let target_id = working.resolve_alias_id(sug.target_asset_id);
        let incoming_id = working.resolve_alias_id(sug.incoming_asset_id);
        let target_asset = working.get_asset(target_id).ok_or_else(|| {
            CatalogError::NotFound(format!(
                "target asset {} for suggestion '{suggestion_id}'",
                sug.target_asset_id
            ))
        })?;

        match sug.action {
            LinkActionKind::PromoteSurrogate => {
                if !target_asset.is_surrogate || target_id != sug.target_asset_id {
                    return Err(CatalogError::invalid_field(
                        "link_suggestion.target_asset_id",
                        format!(
                            "suggestion '{suggestion_id}' target {} is no longer an unpromoted surrogate",
                            sug.target_asset_id
                        ),
                    ));
                }
                if incoming_id != sug.incoming_asset_id {
                    return Err(CatalogError::invalid_field(
                        "link_suggestion.incoming_asset_id",
                        format!(
                            "suggestion '{suggestion_id}' incoming asset {} was already promoted or retired",
                            sug.incoming_asset_id
                        ),
                    ));
                }
                if target_id != incoming_id {
                    let promo_reason = truncate_clean_text(
                        &format!("confirmed link suggestion {suggestion_id}"),
                        512,
                    );
                    emit_op(
                        &mut working,
                        CatalogOp::PromoteAsset {
                            from_id: target_id,
                            to_id: incoming_id,
                            reason: Some(promo_reason),
                        },
                    )?;
                }
                emit_op(
                    &mut working,
                    CatalogOp::SetAssetSurrogate {
                        asset_id: incoming_id,
                        is_surrogate: false,
                    },
                )?;
                emit_op(
                    &mut working,
                    CatalogOp::UpsertLocation {
                        asset_id: incoming_id,
                        binding: sug.incoming_location.clone(),
                    },
                )?;
                if !sug.incoming_fingerprint.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id: incoming_id,
                            fingerprint: sug.incoming_fingerprint.clone(),
                        },
                    )?;
                }
            }
            LinkActionKind::AttachLocation => {
                if incoming_id != sug.incoming_asset_id {
                    return Err(CatalogError::invalid_field(
                        "link_suggestion.incoming_asset_id",
                        format!(
                            "suggestion '{suggestion_id}' incoming asset {} was already merged or retired",
                            sug.incoming_asset_id
                        ),
                    ));
                }
                emit_op(
                    &mut working,
                    CatalogOp::UpsertLocation {
                        asset_id: target_id,
                        binding: sug.incoming_location.clone(),
                    },
                )?;
                let fp_delta = missing_fingerprint_fields(
                    &target_asset.fingerprint,
                    &sug.incoming_fingerprint,
                );
                if !fp_delta.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id: target_id,
                            fingerprint: fp_delta,
                        },
                    )?;
                }
                // Retire temporary standalone incoming asset without PromoteAsset so target's
                // byte_len, format, fingerprint, and is_surrogate state are preserved intact.
                if sug.incoming_asset_id != target_id
                    && working.get_asset(sug.incoming_asset_id).is_some()
                {
                    emit_op(
                        &mut working,
                        CatalogOp::DeleteAsset {
                            asset_id: sug.incoming_asset_id,
                        },
                    )?;
                }
            }
        }
        emit_op(
            &mut working,
            CatalogOp::ResolveLinkSuggestion {
                suggestion_id: suggestion_id.to_owned(),
                status: LinkSuggestionStatus::Confirmed,
            },
        )?;

        // Auto-reject sibling pending suggestions competing for the same incoming asset (or same promoted surrogate).
        let siblings: Vec<String> = state
            .link_suggestions()
            .into_iter()
            .filter(|other| {
                other.id != suggestion_id
                    && other.status == LinkSuggestionStatus::Pending
                    && (other.incoming_asset_id == sug.incoming_asset_id
                        || (sug.action == LinkActionKind::PromoteSurrogate
                            && other.action == LinkActionKind::PromoteSurrogate
                            && other.target_asset_id == sug.target_asset_id))
            })
            .map(|other| other.id)
            .collect();
        for sib_id in siblings {
            emit_op(
                &mut working,
                CatalogOp::ResolveLinkSuggestion {
                    suggestion_id: sib_id,
                    status: LinkSuggestionStatus::Rejected,
                },
            )?;
        }
    } else {
        emit_op(
            &mut working,
            CatalogOp::ResolveLinkSuggestion {
                suggestion_id: suggestion_id.to_owned(),
                status: LinkSuggestionStatus::Rejected,
            },
        )?;
    }

    *state = working;
    Ok(events)
}

/// Manually promotes a surrogate or retired `from_id` asset to canonical `to_id`.
pub fn promote_asset_in_state(
    state: &mut CatalogState,
    actor_id: &crate::model::ActorId,
    from_id: AssetId,
    to_id: AssetId,
    reason: Option<String>,
) -> Result<Vec<CatalogEvent>> {
    let resolved_from = state.resolve_alias_id(from_id);
    let resolved_to = state.resolve_alias_id(to_id);
    if state.get_asset(resolved_from).is_none() {
        return Err(CatalogError::NotFound(format!("asset {from_id}")));
    }
    let clean_reason = reason
        .map(|r| truncate_clean_text(&r, 512))
        .filter(|r| !r.is_empty());
    let (mut clock, now_ms) = next_clock_for_state(state, actor_id);
    let ev = make_event(
        &mut clock,
        now_ms,
        CatalogOp::PromoteAsset {
            from_id: resolved_from,
            to_id: resolved_to,
            reason: clean_reason,
        },
    )?;
    state.apply_event(&ev)?;
    Ok(vec![ev])
}

#[cfg(test)]
mod tests {
    use super::parse_exif_capture_timestamp_ms;
    use mudroom_core::parse_timestamp_utc_ms;

    #[test]
    fn exif_subsec_and_offset_parse_into_exact_utc_ms() {
        let got =
            parse_exif_capture_timestamp_ms("2026:07:14 10:30:00", Some("250"), Some("-07:00"))
                .unwrap();
        let want = parse_timestamp_utc_ms("2026-07-14T17:30:00.250Z").unwrap();
        assert_eq!(got, want);

        let subsec_only =
            parse_exif_capture_timestamp_ms("2026:07:14 10:30:00", Some("500"), None).unwrap();
        let want_sub = parse_timestamp_utc_ms("2026-07-14T10:30:00.500Z").unwrap();
        assert_eq!(subsec_only, want_sub);

        let compact_off =
            parse_exif_capture_timestamp_ms("2026:07:14 10:30:00", None, Some("+0200")).unwrap();
        let want_off = parse_timestamp_utc_ms("2026-07-14T08:30:00Z").unwrap();
        assert_eq!(compact_off, want_off);
    }
}
