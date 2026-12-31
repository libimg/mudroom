use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use libimg_codec::{DecodedImage, decode_jpeg};
use libimg_core::{ChannelLayout, ResourceBudget, SampleType};
use mudroom_core::{
    AssetId, EndpointUri, RelPath, compute_perceptual_hashes_luma8,
    compute_perceptual_hashes_luma16, compute_perceptual_hashes_rgb8,
    compute_perceptual_hashes_rgb16, compute_perceptual_hashes_rgba8,
    compute_perceptual_hashes_rgba16,
};
use roxmltree::{Document, ParsingOptions};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, TempDir};
use url::Url;
use walkdir::WalkDir;

use crate::{
    adapter::{
        ColorLabelPolicy, ConflictRecord, ConversionPolicy, ConversionReport, ExportOptions,
        FidelityTier, FieldDiagnostic, PickRejectPolicy, SidecarConflictPolicy, VirtualCopyPolicy,
    },
    crdt::{CatalogEvent, CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        Asset, ColorLabel, Flag, IptcCore, LocationBinding, PairKey, Rating, Variant, VariantId,
    },
    xmp::{
        DEFAULT_MAX_XMP_BYTES, ForeignAttribute, NS_RDF, SidecarNaming, XmpSidecar,
        escape_xml_attr, resolve_sidecars_for_asset, sidecar_rel_path,
    },
};

pub(crate) const PASSTHROUGH_XMP_FOREIGN_KEY: &str = "xmp_foreign";
pub(crate) const NS_PHOTOSHOP: &str = "http://ns.adobe.com/photoshop/1.0/";
pub(crate) const NS_IPTC_CORE: &str = "http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/";
pub(crate) const NS_XMP_RIGHTS: &str = "http://ns.adobe.com/xap/1.0/rights/";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct XmpForeignEnvelope {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub namespaces: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_attrs: Vec<ForeignAttribute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_children: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_descriptions: Vec<String>,
}

impl XmpForeignEnvelope {
    pub fn from_sidecar(sidecar: &XmpSidecar) -> Option<Self> {
        if sidecar.foreign_attrs.is_empty()
            && sidecar.foreign_children.is_empty()
            && sidecar.foreign_descriptions.is_empty()
        {
            return None;
        }
        Some(Self {
            namespaces: sidecar.namespaces.clone(),
            foreign_attrs: sidecar.foreign_attrs.clone(),
            foreign_children: sidecar.foreign_children.clone(),
            foreign_descriptions: sidecar.foreign_descriptions.clone(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.foreign_attrs.is_empty()
            && self.foreign_children.is_empty()
            && self.foreign_descriptions.is_empty()
    }

    pub fn apply_to_sidecar(&self, sidecar: &mut XmpSidecar) {
        for (pfx, uri) in &self.namespaces {
            sidecar
                .namespaces
                .entry(pfx.clone())
                .or_insert_with(|| uri.clone());
        }
        for attr in &self.foreign_attrs {
            if !sidecar
                .foreign_attrs
                .iter()
                .any(|a| a.namespace == attr.namespace && a.local_name == attr.local_name)
            {
                sidecar.foreign_attrs.push(attr.clone());
            }
        }
        for child in &self.foreign_children {
            if !sidecar.foreign_children.contains(child) {
                sidecar.foreign_children.push(child.clone());
            }
        }
        for desc in &self.foreign_descriptions {
            if !sidecar.foreign_descriptions.contains(desc) {
                sidecar.foreign_descriptions.push(desc.clone());
            }
        }
    }
}

pub(crate) fn file_uri_to_local_string(uri: &EndpointUri) -> String {
    Url::parse(uri.as_str())
        .ok()
        .and_then(|u| u.to_file_path().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            let s = uri.as_str();
            s.strip_prefix("file://").unwrap_or(s).to_owned()
        })
}

pub(crate) const CORE_DATA_EPOCH_OFFSET_SECS: i64 = 978_307_200;

pub(crate) fn unix_secs_to_iso8601(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

pub(crate) fn coredata_to_iso8601(secs_since_2001: f64) -> Option<String> {
    if !secs_since_2001.is_finite() {
        return None;
    }
    let floored = secs_since_2001.floor();
    if floored < (i64::MIN as f64) || floored > ((i64::MAX - CORE_DATA_EPOCH_OFFSET_SECS) as f64) {
        return None;
    }
    let unix_secs = (floored as i64).checked_add(CORE_DATA_EPOCH_OFFSET_SECS)?;
    Some(unix_secs_to_iso8601(unix_secs))
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_700_000_000_000, |d| {
            i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
        })
}

pub(crate) fn make_event(clock: &mut HlcClock, now_ms: i64, op: CatalogOp) -> Result<CatalogEvent> {
    CatalogEvent::new(clock.tick(now_ms), op)
}

pub(crate) fn non_empty_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn dir_endpoint_uri(path: &Path) -> Result<EndpointUri> {
    let target = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let abs = std::path::absolute(target)
        .map_err(|e| CatalogError::Io(format!("resolve path '{}': {e}", target.display())))?;
    let url = Url::from_file_path(&abs)
        .map_err(|()| CatalogError::InvalidPath(format!("non-URI path '{}'", abs.display())))?;
    EndpointUri::parse(url.as_str()).map_err(Into::into)
}

pub(crate) fn hash_file_blake3(path: &Path) -> Result<(AssetId, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((AssetId(hasher.finalize()), total))
}

pub(crate) fn offline_surrogate_id(kind: &str, key: &str) -> AssetId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mudroom:offline:v1:");
    hasher.update(kind.as_bytes());
    hasher.update(b":");
    hasher.update(key.as_bytes());
    AssetId(hasher.finalize())
}

pub(crate) fn mark_asset_surrogate(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    asset_id: AssetId,
) -> Result<()> {
    let ev = make_event(
        clock,
        now_ms,
        CatalogOp::SetAssetSurrogate {
            asset_id,
            is_surrogate: true,
        },
    )?;
    state.apply_event(&ev)
}

pub(crate) fn sanitize_rel_path(raw: &str) -> Result<RelPath> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(CatalogError::InvalidPath(format!(
                "path traversal segment '..' in '{raw}'"
            )));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(CatalogError::InvalidPath(format!(
            "empty relative path '{raw}'"
        )));
    }
    RelPath::parse(&parts.join("/")).map_err(Into::into)
}

/// Detects active Lightroom / Capture One / SQLite lock files and non-empty `-wal` / `-journal` journals.
pub(crate) fn detect_sqlite_locks(db_path: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let s = db_path.as_os_str().to_string_lossy();
    candidates.push(PathBuf::from(format!("{s}-lock")));
    candidates.push(PathBuf::from(format!("{s}.lock")));
    candidates.push(PathBuf::from(format!("{s}.lck")));
    let is_lrcat = db_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lrcat"));
    if is_lrcat && let Some(stem) = db_path.with_extension("").to_str() {
        let lrcat_lock = PathBuf::from(format!("{stem}.lrcat-lock"));
        let lrcat_dot_lock = PathBuf::from(format!("{stem}.lrcat.lock"));
        if !candidates.contains(&lrcat_lock) {
            candidates.push(lrcat_lock);
        }
        if !candidates.contains(&lrcat_dot_lock) {
            candidates.push(lrcat_dot_lock);
        }
    }
    if let Some(parent) = db_path.parent() {
        candidates.push(parent.join(".lock"));
        candidates.push(parent.join("write.lock"));
    }

    let mut found: Vec<PathBuf> = candidates.into_iter().filter(|p| p.exists()).collect();

    for journal_suffix in ["-wal", "-journal"] {
        let j_path = PathBuf::from(format!("{s}{journal_suffix}"));
        if let Ok(meta) = fs::metadata(&j_path)
            && meta.len() > 0
        {
            found.push(j_path);
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Opens a foreign SQLite catalog strictly read-only, failing closed on active locks unless `ignore_locks` is true.
pub(crate) fn open_sqlite_readonly(
    db_path: &Path,
    ignore_locks: bool,
    report: &mut ConversionReport,
) -> Result<(Connection, Option<TempDir>)> {
    if !db_path.exists() {
        return Err(CatalogError::NotFound(format!(
            "catalog database '{}' does not exist",
            db_path.display()
        )));
    }
    let locks = detect_sqlite_locks(db_path);
    if !locks.is_empty() {
        let lock_list: Vec<String> = locks
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        if !ignore_locks {
            return Err(CatalogError::Conflict(format!(
                "active catalog lock(s) detected for '{}': [{}]; close the host application or pass --ignore-locks for a read-only snapshot copy",
                db_path.display(),
                lock_list.join(", ")
            )));
        }
        report.warnings.push(format!(
            "lock(s) [{}] bypassed via --ignore-locks; reading isolated temporary snapshot copy of '{}'",
            lock_list.join(", "),
            db_path.display()
        ));
        let snap_dir = TempDir::new()?;
        let file_name = db_path
            .file_name()
            .ok_or_else(|| CatalogError::InvalidPath("catalog DB missing file name".into()))?;
        let snap_db = snap_dir.path().join(file_name);
        fs::copy(db_path, &snap_db)?;
        let s = db_path.as_os_str().to_string_lossy();
        for suffix in ["-wal", "-shm", "-journal"] {
            let aux = PathBuf::from(format!("{s}{suffix}"));
            if aux.exists() {
                if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    ensure_path_inside_root(parent, &aux)?;
                }
                let snap_aux = snap_dir
                    .path()
                    .join(format!("{}{suffix}", file_name.to_string_lossy()));
                let _ = fs::copy(&aux, &snap_aux);
            }
        }
        let conn = Connection::open_with_flags(
            &snap_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| {
            CatalogError::Io(format!("open snapshot SQLite '{}': {e}", snap_db.display()))
        })?;
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(|e| CatalogError::Io(format!("set query_only on snapshot: {e}")))?;
        return Ok((conn, Some(snap_dir)));
    }

    // Use `immutable=1` URI when opening cleanly so WAL-mode DBs never create `-shm` in the source dir.
    let conn = if let Ok(abs) = std::path::absolute(db_path)
        && let Ok(mut u) = Url::from_file_path(&abs)
    {
        u.set_query(Some("mode=ro&immutable=1"));
        Connection::open_with_flags(
            u.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    } else {
        Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    }
    .map_err(|e| {
        CatalogError::Io(format!(
            "open read-only SQLite '{}': {e}",
            db_path.display()
        ))
    })?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| CatalogError::Io(format!("set query_only: {e}")))?;
    Ok((conn, None))
}

/// Writes a new or backup-verified SQLite catalog copy atomically after running `PRAGMA integrity_check`.
pub(crate) fn write_sqlite_copy_verified(
    target_path: &Path,
    dry_run: bool,
    builder: impl FnOnce(&Connection) -> Result<()>,
) -> Result<Option<PathBuf>> {
    let locks = detect_sqlite_locks(target_path);
    if !locks.is_empty() {
        let lock_list: Vec<String> = locks
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        return Err(CatalogError::Conflict(format!(
            "refusing to write SQLite copy '{}': active lock(s) [{}]",
            target_path.display(),
            lock_list.join(", ")
        )));
    }

    if dry_run {
        let mem = Connection::open_in_memory()
            .map_err(|e| CatalogError::Io(format!("open in-memory dry-run SQLite: {e}")))?;
        builder(&mem)?;
        return Ok(None);
    }

    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let mut backup_path = None;
    if target_path.exists() {
        let (orig_hash, orig_len) = hash_file_blake3(target_path)?;
        let file_name = target_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "catalog.db".to_owned());
        let bak = parent.join(format!("{file_name}.mudroom.bak"));
        let mut src_file = File::open(target_path)?;
        let mut bak_tmp = NamedTempFile::new_in(parent)?;
        io::copy(&mut src_file, &mut bak_tmp)?;
        bak_tmp.as_file().sync_all()?;
        bak_tmp
            .persist(&bak)
            .map_err(|e| CatalogError::Io(e.error.to_string()))?;
        let (bak_hash, bak_len) = hash_file_blake3(&bak)?;
        if bak_hash != orig_hash || bak_len != orig_len {
            return Err(CatalogError::Io(format!(
                "backup verification failed for '{}'",
                bak.display()
            )));
        }
        backup_path = Some(bak);
    }

    let tmp = NamedTempFile::new_in(parent)?;
    {
        let conn = Connection::open(tmp.path()).map_err(|e| {
            CatalogError::Io(format!("create SQLite '{}': {e}", tmp.path().display()))
        })?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| CatalogError::Io(format!("begin SQLite transaction: {e}")))?;
        builder(&conn)?;
        conn.execute_batch("COMMIT;")
            .map_err(|e| CatalogError::Io(format!("commit SQLite transaction: {e}")))?;
        let check: String = conn
            .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
            .map_err(|e| CatalogError::Io(format!("SQLite integrity_check failed: {e}")))?;
        if !check.eq_ignore_ascii_case("ok") {
            return Err(CatalogError::Io(format!(
                "SQLite integrity_check returned '{check}'"
            )));
        }
    }
    tmp.as_file().sync_all()?;
    tmp.persist(target_path)
        .map_err(|e| CatalogError::Io(e.error.to_string()))?;
    Ok(backup_path)
}

pub(crate) fn sqlite_table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

pub(crate) fn sqlite_table_columns(conn: &Connection, table: &str) -> BTreeSet<String> {
    let mut cols = BTreeSet::new();
    let sql = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
    if let Ok(mut stmt) = conn.prepare(&sql)
        && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1))
    {
        for col in rows.flatten() {
            cols.insert(col);
        }
    }
    cols
}

pub(crate) fn normalize_color_label_for_policy(
    raw: &str,
    policy: ColorLabelPolicy,
    target_five_color: bool,
    report: &mut ConversionReport,
    asset_id: Option<AssetId>,
    field: &str,
) -> Result<Option<ColorLabel>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let label = ColorLabel::parse(trimmed)?;
    let key = label.canonical_key();
    if target_five_color
        && matches!(
            key.as_str(),
            "orange" | "pink" | "magenta" | "gray" | "grey" | "black" | "white"
        )
    {
        match policy {
            ColorLabelPolicy::StrictFiveColor => {
                let mapped = match key.as_str() {
                    "orange" => Some("Yellow"),
                    "pink" | "magenta" => Some("Purple"),
                    _ => None,
                };
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Approximate,
                    field: field.to_owned(),
                    asset_id,
                    path: None,
                    message: match mapped {
                        Some(m) => format!(
                            "ColorLabelPolicy::StrictFiveColor mapped '{trimmed}' -> '{m}'"
                        ),
                        None => format!(
                            "ColorLabelPolicy::StrictFiveColor dropped non-5-color label '{trimmed}'"
                        ),
                    },
                });
                return mapped.map(ColorLabel::parse).transpose();
            }
            ColorLabelPolicy::CanonicalVocabulary => {
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Approximate,
                    field: field.to_owned(),
                    asset_id,
                    path: None,
                    message: format!(
                        "non-5-color label '{trimmed}' preserved in xmp:Label under CanonicalVocabulary; 5-color targets may treat it as custom or unmapped"
                    ),
                });
            }
            ColorLabelPolicy::PreserveRawString => {}
        }
    }
    Ok(Some(label))
}

/// Resolves relative path for an asset inside an export tree (preferring its first location's rel_path).
pub(crate) fn asset_export_rel_path(asset: &Asset) -> Result<RelPath> {
    if let Some(loc) = asset
        .locations
        .iter()
        .find(|l| l.present)
        .or_else(|| asset.locations.first())
    {
        return Ok(loc.rel_path.clone());
    }
    let ext = asset
        .format
        .as_deref()
        .map(|f| f.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| "raw".to_owned());
    RelPath::parse(&format!("{}.{ext}", asset.id.to_hex())).map_err(Into::into)
}

/// Plans & optionally writes `.xmp` sidecars for every active asset with collision protection.
pub(crate) fn export_assets_to_xmp_dir(
    catalog: &CatalogState,
    root_dir: Option<&Path>,
    opts: &ExportOptions,
    target_five_color: bool,
    extra_decorator: impl Fn(&Asset, &mut XmpSidecar, &mut ConversionReport) -> Result<()>,
    report: &mut ConversionReport,
) -> Result<Vec<(RelPath, String)>> {
    let assets = catalog.active_assets();
    report.assets_processed = assets.len();
    report.collections_processed = catalog.active_collections().len();

    let naming = if opts.policy.sidecar_naming != SidecarNaming::Auto {
        opts.policy.sidecar_naming
    } else {
        opts.sidecar_naming
    };

    // Detect stem collisions (`IMG_0001.CR3` + `IMG_0001.JPG` in same dir) up front.
    let mut stem_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut asset_paths = Vec::with_capacity(assets.len());
    for asset in &assets {
        let rel = asset_export_rel_path(asset)?;
        let parent = rel.parent_dir().to_owned();
        let (stem, _) = rel.stem_and_ext();
        *stem_counts.entry((parent, stem.to_owned())).or_default() += 1;
        asset_paths.push((asset, rel));
    }

    let mut written = Vec::new();
    let mut used_sidecar_paths = BTreeSet::new();

    for (asset, asset_rel) in asset_paths {
        let parent = asset_rel.parent_dir().to_owned();
        let (stem, _) = asset_rel.stem_and_ext();
        let stem_collides = stem_counts
            .get(&(parent, stem.to_owned()))
            .copied()
            .unwrap_or(0)
            > 1;

        let chosen_naming = match naming {
            SidecarNaming::Auto if stem_collides => {
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Lossless,
                    field: "sidecar_naming".to_owned(),
                    asset_id: Some(asset.id),
                    path: Some(asset_rel.to_string()),
                    message:
                        "stem collision (e.g. RAW+JPEG pair) promoted sidecar to <file>.<ext>.xmp"
                            .to_owned(),
                });
                SidecarNaming::FileWithExt
            }
            other => other,
        };

        let mut xmp_rel = sidecar_rel_path(&asset_rel, chosen_naming)?;
        if !used_sidecar_paths.insert(xmp_rel.clone()) {
            let full_rel = sidecar_rel_path(&asset_rel, SidecarNaming::FileWithExt)?;
            if used_sidecar_paths.insert(full_rel.clone()) {
                xmp_rel = full_rel;
            } else {
                let (stem_f, _) = full_rel.stem_and_ext();
                let dir_p = full_rel.parent_dir();
                let sep = if dir_p.is_empty() { "" } else { "/" };
                xmp_rel = RelPath::parse(&format!(
                    "{dir_p}{sep}{stem_f}.{}.xmp",
                    asset.id.short_hex_8()
                ))?;
                used_sidecar_paths.insert(xmp_rel.clone());
                report.conflicts.push(ConflictRecord {
                    target: asset_rel.to_string(),
                    asset_id: Some(asset.id),
                    fields: vec!["sidecar_path".to_owned()],
                    message: format!(
                        "multiple assets share relative path '{asset_rel}'; disambiguated sidecar to '{xmp_rel}'"
                    ),
                });
            }
        }

        let disk_path = root_dir.map(|r| r.join(xmp_rel.as_str()));
        let mut sidecar = match disk_path.as_ref().filter(|p| p.exists()) {
            Some(p) => {
                let mut existing = XmpSidecar::read_file(p)?;
                existing.update_from_asset(asset);
                existing
            }
            None => XmpSidecar::from_asset(asset),
        };
        // Restore any preserved foreign XML namespaces/attrs/subtrees stored in canonical passthrough.
        if let Some(master) = asset
            .variants
            .values()
            .find(|v| v.is_master)
            .or_else(|| asset.variants.values().next())
            && let Some(raw_env) = master.foreign_passthrough.get(PASSTHROUGH_XMP_FOREIGN_KEY)
            && let Ok(env) = serde_json::from_str::<XmpForeignEnvelope>(raw_env)
        {
            env.apply_to_sidecar(&mut sidecar);
        }

        if let Some(ref lbl) = sidecar.metadata.color_label {
            let normalized = normalize_color_label_for_policy(
                lbl.as_str(),
                opts.policy.color_labels,
                target_five_color,
                report,
                Some(asset.id),
                "xmp:Label",
            )?;
            sidecar.metadata.color_label = normalized;
        }

        if opts.policy.pick_reject == PickRejectPolicy::MirrorRejectToNegativeRating
            && sidecar.metadata.flag == Flag::Reject
            && sidecar.metadata.rating == Rating::UNRATED
        {
            sidecar.metadata.rating = Rating::REJECTED;
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "xmp:Rating".to_owned(),
                asset_id: Some(asset.id),
                path: Some(xmp_rel.to_string()),
                message: "mirrored Flag::Reject to xmp:Rating=-1 per PickRejectPolicy".to_owned(),
            });
        }

        if opts.policy.virtual_copies == VirtualCopyPolicy::FlattenMasterOnly
            && sidecar.variants.len() > 1
        {
            let omitted = sidecar.variants.len() - 1;
            sidecar.variants.retain(|v| v.is_master);
            if sidecar.variants.is_empty()
                && let Some(first) = asset.variants.values().next()
            {
                sidecar.variants.push(first.clone());
            }
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "mudroom:Variant".to_owned(),
                asset_id: Some(asset.id),
                path: Some(xmp_rel.to_string()),
                message: format!(
                    "flattened {omitted} non-master virtual copy variant(s) per VirtualCopyPolicy::FlattenMasterOnly"
                ),
            });
        }

        if asset.metadata.iptc != IptcCore::default() {
            apply_iptc_to_sidecar(&asset.metadata.iptc, &mut sidecar);
        }

        extra_decorator(asset, &mut sidecar, report)?;

        let xml = sidecar.to_xml_string()?;
        if !opts.dry_run
            && let Some(ref target) = disk_path
        {
            write_atomic(target, xml.as_bytes())?;
        }
        report.sidecars_written += 1;
        report.assets_updated += 1;
        written.push((xmp_rel, xml));
    }

    Ok(written)
}

pub(crate) fn upsert_foreign_attr(
    attrs: &mut Vec<ForeignAttribute>,
    prefix: &str,
    namespace: &str,
    local_name: &str,
    value: impl Into<String>,
) {
    let val = value.into();
    if let Some(existing) = attrs
        .iter_mut()
        .find(|a| a.namespace.as_deref() == Some(namespace) && a.local_name == local_name)
    {
        existing.value = val;
    } else {
        attrs.push(ForeignAttribute {
            prefix: Some(prefix.to_owned()),
            namespace: Some(namespace.to_owned()),
            local_name: local_name.to_owned(),
            value: val,
        });
    }
}

pub(crate) fn remove_foreign_attr(
    attrs: &mut Vec<ForeignAttribute>,
    namespace: &str,
    local_name: &str,
) {
    attrs.retain(|a| !(a.namespace.as_deref() == Some(namespace) && a.local_name == local_name));
}

pub(crate) struct ImportedAssetInfo {
    pub asset_id: AssetId,
    pub byte_len: Option<u64>,
    pub format: Option<String>,
    pub pair_key: Option<PairKey>,
    pub location: Option<LocationBinding>,
}

pub(crate) fn apply_sidecar_to_state(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    info: ImportedAssetInfo,
    sidecar: &XmpSidecar,
) -> Result<()> {
    let ImportedAssetInfo {
        asset_id,
        byte_len,
        format,
        pair_key,
        location,
    } = info;
    let existing = state.get_asset(asset_id);
    let mut apply = |op: CatalogOp| -> Result<()> {
        let ev = make_event(clock, now_ms, op)?;
        state.apply_event(&ev)
    };

    apply(CatalogOp::UpsertAsset {
        asset_id,
        byte_len,
        format,
        pair_key,
    })?;

    if sidecar.metadata.rating != Rating::UNRATED {
        apply(CatalogOp::SetRating {
            asset_id,
            rating: sidecar.metadata.rating,
        })?;
    }
    if sidecar.metadata.flag != Flag::None {
        apply(CatalogOp::SetFlag {
            asset_id,
            flag: sidecar.metadata.flag,
        })?;
    }
    if let Some(ref lbl) = sidecar.metadata.color_label {
        apply(CatalogOp::SetColorLabel {
            asset_id,
            label: Some(lbl.clone()),
        })?;
    }
    if let Some(ref title) = sidecar.metadata.title {
        apply(CatalogOp::SetTitle {
            asset_id,
            title: Some(title.clone()),
        })?;
    }
    if let Some(ref description) = sidecar.metadata.description {
        apply(CatalogOp::SetDescription {
            asset_id,
            description: Some(description.clone()),
        })?;
    }
    if !sidecar.metadata.creator.is_empty() {
        apply(CatalogOp::SetCreator {
            asset_id,
            creator: sidecar.metadata.creator.clone(),
        })?;
    }
    if let Some(ref rights) = sidecar.metadata.rights {
        apply(CatalogOp::SetRights {
            asset_id,
            rights: Some(rights.clone()),
        })?;
    }

    let m = &sidecar.metadata;
    if m.capture_time.is_some()
        || m.camera_make.is_some()
        || m.camera_model.is_some()
        || m.lens.is_some()
        || m.orientation.is_some()
        || m.gps.is_some()
    {
        let em = existing.as_ref().map(|a| &a.metadata);
        apply(CatalogOp::SetCaptureInfo {
            asset_id,
            capture_time: m
                .capture_time
                .clone()
                .or_else(|| em.and_then(|x| x.capture_time.clone())),
            camera_make: m
                .camera_make
                .clone()
                .or_else(|| em.and_then(|x| x.camera_make.clone())),
            camera_model: m
                .camera_model
                .clone()
                .or_else(|| em.and_then(|x| x.camera_model.clone())),
            lens: m.lens.clone().or_else(|| em.and_then(|x| x.lens.clone())),
            orientation: m.orientation.or_else(|| em.and_then(|x| x.orientation)),
            gps: m.gps.or_else(|| em.and_then(|x| x.gps)),
        })?;
    }

    for tag in &sidecar.metadata.tags {
        apply(CatalogOp::AddTag {
            asset_id,
            tag: tag.clone(),
        })?;
    }

    for entry in sidecar.metadata.typed_tags.values() {
        apply(CatalogOp::SetTypedTag {
            asset_id,
            key: entry.key.clone(),
            value: Some(entry.value.clone()),
            provenance: entry.provenance.clone(),
        })?;
    }

    for (key, provenance) in &sidecar.metadata.rejected_tags {
        apply(CatalogOp::SetTypedTag {
            asset_id,
            key: key.clone(),
            value: None,
            provenance: provenance.clone(),
        })?;
    }

    for region in &sidecar.metadata.face_regions {
        if let crate::model::RegionSubject::Named(ref person_id) = region.subject
            && let Some(ref dn) = region.display_name
        {
            apply(CatalogOp::UpsertPerson {
                person_id: person_id.clone(),
                display_name: Some(dn.clone()),
                cover_region: None,
                hidden: None,
            })?;
        }
        apply(CatalogOp::UpsertFaceRegion {
            asset_id,
            region: region.clone(),
        })?;
    }

    if let Some(iptc) = extract_iptc_from_sidecar(sidecar) {
        apply(CatalogOp::SetIptc { asset_id, iptc })?;
    }

    if let Some(binding) = location {
        apply(CatalogOp::UpsertLocation { asset_id, binding })?;
    }

    let mut fp = mudroom_core::CaptureFingerprint::default();
    if let Some(ref ct) = m.capture_time {
        fp.set_capture_time_str(ct);
    }
    if fp.camera_make.is_none() {
        fp.camera_make.clone_from(&m.camera_make);
    }
    if fp.camera_model.is_none() {
        fp.camera_model.clone_from(&m.camera_model);
    }
    crate::matching::enrich_fingerprint_from_xmp(&mut fp, sidecar);
    fp.sanitize();
    if !fp.is_empty() {
        if let Some(ref ex) = existing {
            let fp_delta = crate::matching::missing_fingerprint_fields(&ex.fingerprint, &fp);
            if !fp_delta.is_empty() {
                apply(CatalogOp::SetCaptureFingerprint {
                    asset_id,
                    fingerprint: fp_delta,
                })?;
            }
        } else {
            apply(CatalogOp::SetCaptureFingerprint {
                asset_id,
                fingerprint: fp,
            })?;
        }
    }

    if !sidecar.variants.is_empty() {
        for v in &sidecar.variants {
            let mut variant = v.clone();
            if variant.is_master
                && let Some(env) = XmpForeignEnvelope::from_sidecar(sidecar)
                && !env.is_empty()
            {
                variant.foreign_passthrough.insert(
                    PASSTHROUGH_XMP_FOREIGN_KEY.to_owned(),
                    serde_json::to_string(&env)?,
                );
            }
            apply(CatalogOp::UpsertVariant {
                asset_id,
                variant,
                base_revs: Vec::new(),
            })?;
        }
    } else {
        let foreign_env = XmpForeignEnvelope::from_sidecar(sidecar).filter(|e| !e.is_empty());
        if sidecar.look_profile_id.is_some()
            || sidecar.edit_delta.is_some()
            || foreign_env.is_some()
        {
            let existing_master = existing
                .as_ref()
                .and_then(|a| a.variants.get(&VariantId::master()).cloned());
            let mut variant = existing_master.unwrap_or_else(Variant::master);
            if variant.look_profile_id.is_none() {
                variant.look_profile_id.clone_from(&sidecar.look_profile_id);
            }
            if let Some(ref incoming_delta) = sidecar.edit_delta {
                merge_edit_delta_if_unset_common(&mut variant.edit_delta, incoming_delta);
            }
            if let Some(env) = foreign_env {
                variant.foreign_passthrough.insert(
                    PASSTHROUGH_XMP_FOREIGN_KEY.to_owned(),
                    serde_json::to_string(&env)?,
                );
            }
            apply(CatalogOp::UpsertVariant {
                asset_id,
                variant,
                base_revs: Vec::new(),
            })?;
        }
    }

    Ok(())
}

pub(crate) fn merge_edit_delta_if_unset_common(
    dst: &mut crate::model::EditDelta,
    src: &crate::model::EditDelta,
) {
    if dst.ev_delta.is_none() {
        dst.ev_delta = src.ev_delta;
    }
    if dst.wb_temp_k.is_none() {
        dst.wb_temp_k = src.wb_temp_k;
    }
    if dst.wb_tint.is_none() {
        dst.wb_tint = src.wb_tint;
    }
    if dst.contrast.is_none() {
        dst.contrast = src.contrast;
    }
    if dst.highlights.is_none() {
        dst.highlights = src.highlights;
    }
    if dst.shadows.is_none() {
        dst.shadows = src.shadows;
    }
    if dst.whites.is_none() {
        dst.whites = src.whites;
    }
    if dst.blacks.is_none() {
        dst.blacks = src.blacks;
    }
    if dst.clarity.is_none() {
        dst.clarity = src.clarity;
    }
    if dst.vibrance.is_none() {
        dst.vibrance = src.vibrance;
    }
    if dst.saturation.is_none() {
        dst.saturation = src.saturation;
    }
    if dst.crop.is_none() {
        dst.crop = src.crop;
    }
    if dst.rotation_deg.is_none() {
        dst.rotation_deg = src.rotation_deg;
    }
    if dst.tone_curve.is_empty() {
        dst.tone_curve = src.tone_curve.clone();
    }
    for (k, v) in &src.extra {
        dst.extra.entry(k.clone()).or_insert_with(|| v.clone());
    }
}

/// Shared disk `.xmp` sidecar resolution (`<stem>.xmp` vs `<file>.<ext>.xmp`) + conflict handling.
pub(crate) fn load_best_sidecar_for_asset(
    parent_dir: &Path,
    rel_path: &RelPath,
    asset_id: Option<AssetId>,
    policy: &ConversionPolicy,
    report: &mut ConversionReport,
) -> Result<Option<(RelPath, XmpSidecar)>> {
    let stem_rel = sidecar_rel_path(rel_path, SidecarNaming::Stem)?;
    let full_rel = sidecar_rel_path(rel_path, SidecarNaming::FileWithExt)?;
    let stem_disk = parent_dir.join(stem_rel.file_name());
    let full_disk = parent_dir.join(full_rel.file_name());

    let mut candidates: Vec<(RelPath, String)> = Vec::new();
    if stem_disk.is_file() {
        ensure_path_inside_root(parent_dir, &stem_disk)?;
        candidates.push((
            stem_rel.clone(),
            read_limited_string(&stem_disk, "XMP", DEFAULT_MAX_XMP_BYTES)?,
        ));
    }
    if full_rel != stem_rel && full_disk.is_file() {
        ensure_path_inside_root(parent_dir, &full_disk)?;
        candidates.push((
            full_rel.clone(),
            read_limited_string(&full_disk, "XMP", DEFAULT_MAX_XMP_BYTES)?,
        ));
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    let borrowed: Vec<(RelPath, &str)> = candidates
        .iter()
        .map(|(p, s)| (p.clone(), s.as_str()))
        .collect();
    let res = resolve_sidecars_for_asset(rel_path, asset_id, &borrowed)?;
    if let Some(conflict) = res.conflict {
        match policy.sidecar_conflict {
            SidecarConflictPolicy::FailOnDivergence => {
                report.conflicts.push(ConflictRecord {
                    target: rel_path.to_string(),
                    asset_id,
                    fields: conflict.differing_fields,
                    message: format!(
                        "divergent sidecars '{}' and '{}'",
                        conflict.stem_path, conflict.full_path
                    ),
                });
            }
            SidecarConflictPolicy::PreferFileWithExt => {
                report.warnings.push(format!(
                    "sidecars '{}' and '{}' diverged; preferred '{}'",
                    conflict.stem_path, conflict.full_path, conflict.full_path
                ));
            }
            SidecarConflictPolicy::PreferStem => {
                report.warnings.push(format!(
                    "sidecars '{}' and '{}' diverged; preferred '{}'",
                    conflict.stem_path, conflict.full_path, conflict.stem_path
                ));
                if let Some((_, xml)) = candidates.iter().find(|(p, _)| p == &stem_rel) {
                    return Ok(Some((stem_rel, XmpSidecar::parse(xml)?)));
                }
            }
        }
    }
    Ok(res.sidecar.map(|s| (res.target_path, s)))
}

pub(crate) struct PairedMediaProbe {
    pub asset_id: Option<AssetId>,
    pub byte_len: Option<u64>,
    pub media_rel: RelPath,
    pub present: bool,
    pub format: Option<String>,
}

/// Probes paired media beside an `.xmp` sidecar on disk (`<file>.<ext>` or unique `<stem>.<ext>`).
pub(crate) fn probe_xmp_paired_media(
    xmp_file: &Path,
    xmp_rel: &RelPath,
    sidecar: &XmpSidecar,
) -> Result<PairedMediaProbe> {
    let parent_dir = non_empty_parent(xmp_file);
    let stem_name = xmp_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let parent_rel = xmp_rel.parent_dir();
    let join_rel = |fname: &str| -> Result<RelPath> {
        let s = if parent_rel.is_empty() {
            fname.to_owned()
        } else {
            format!("{parent_rel}/{fname}")
        };
        RelPath::parse(&s).map_err(Into::into)
    };

    // 1. `<file>.<ext>.xmp` -> `<file>.<ext>`
    let exact_media = parent_dir.join(stem_name);
    if exact_media.is_file() {
        let (id, len) = hash_file_blake3(&exact_media)?;
        let rel = join_rel(stem_name)?;
        let (_, ext) = rel.stem_and_ext();
        let fmt = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
        return Ok(PairedMediaProbe {
            asset_id: Some(id),
            byte_len: Some(len),
            media_rel: rel,
            present: true,
            format: fmt,
        });
    }

    // 2. `<stem>.xmp` -> matching `<stem>.<ext>` (by `sidecar.asset_id` or unique non-`.xmp` file).
    let mut matches = Vec::new();
    if let Ok(rd) = fs::read_dir(parent_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .is_some_and(|e| !e.eq_ignore_ascii_case("xmp"))
                && p.file_stem().and_then(|s| s.to_str()) == Some(stem_name)
            {
                matches.push(p);
            }
        }
    }
    matches.sort();
    if matches.len() == 1 {
        let p = &matches[0];
        let (id, len) = hash_file_blake3(p)?;
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or(stem_name);
        let rel = join_rel(fname)?;
        let (_, ext) = rel.stem_and_ext();
        let fmt = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
        return Ok(PairedMediaProbe {
            asset_id: Some(id),
            byte_len: Some(len),
            media_rel: rel,
            present: true,
            format: fmt,
        });
    } else if matches.len() > 1
        && let Some(want_id) = sidecar.asset_id
    {
        for p in matches {
            let (id, len) = hash_file_blake3(&p)?;
            if id == want_id {
                let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or(stem_name);
                let rel = join_rel(fname)?;
                let (_, ext) = rel.stem_and_ext();
                let fmt = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
                return Ok(PairedMediaProbe {
                    asset_id: Some(id),
                    byte_len: Some(len),
                    media_rel: rel,
                    present: true,
                    format: fmt,
                });
            }
        }
    }

    // Offline XMP: strip trailing `.xmp` so re-exporting never creates `.xmp.xmp`.
    let clean_rel = if stem_name.is_empty() {
        xmp_rel.clone()
    } else {
        join_rel(stem_name).unwrap_or_else(|_| xmp_rel.clone())
    };
    Ok(PairedMediaProbe {
        asset_id: None,
        byte_len: None,
        media_rel: clean_rel,
        present: false,
        format: None,
    })
}

pub(crate) fn existing_or_master_variant(state: &CatalogState, asset_id: AssetId) -> Variant {
    state
        .get_asset(asset_id)
        .and_then(|resolved| {
            resolved
                .variants
                .values()
                .find(|v| v.is_master)
                .or_else(|| resolved.variants.values().next())
                .cloned()
        })
        .unwrap_or_else(Variant::master)
}

pub(crate) fn wrap_foreign_child_xml(
    child_xml: &str,
    namespaces: &BTreeMap<String, String>,
) -> String {
    let mut open = String::from("<mudroom_wrap");
    for (pfx, uri) in namespaces {
        if !pfx.is_empty() && pfx != "xml" && pfx != "xmlns" {
            open.push_str(" xmlns:");
            open.push_str(pfx);
            open.push_str("=\"");
            open.push_str(&escape_xml_attr(uri));
            open.push('"');
        }
    }
    if !namespaces.contains_key("rdf") {
        open.push_str(" xmlns:rdf=\"");
        open.push_str(NS_RDF);
        open.push('"');
    }
    open.push('>');
    open.push_str(child_xml);
    open.push_str("</mudroom_wrap>");
    open
}

pub(crate) fn foreign_child_matches(
    child_xml: &str,
    namespaces: &BTreeMap<String, String>,
    target_ns: &str,
    target_local: &str,
) -> bool {
    let wrapped = wrap_foreign_child_xml(child_xml, namespaces);
    let Ok(doc) = Document::parse_with_options(
        &wrapped,
        ParsingOptions {
            allow_dtd: false,
            ..ParsingOptions::default()
        },
    ) else {
        return false;
    };
    doc.root_element()
        .first_element_child()
        .is_some_and(|el| el.has_tag_name((target_ns, target_local)))
}

pub(crate) fn find_foreign_child_xml<'a>(
    sidecar: &'a XmpSidecar,
    target_ns: &str,
    target_local: &str,
) -> Option<&'a str> {
    sidecar
        .foreign_children
        .iter()
        .find(|c| foreign_child_matches(c, &sidecar.namespaces, target_ns, target_local))
        .map(String::as_str)
}

pub(crate) fn remove_foreign_children(
    sidecar: &mut XmpSidecar,
    target_ns: &str,
    target_local: &str,
) {
    let ns_snapshot = sidecar.namespaces.clone();
    sidecar
        .foreign_children
        .retain(|c| !foreign_child_matches(c, &ns_snapshot, target_ns, target_local));
}

pub(crate) fn extract_foreign_child_rdf_list(
    sidecar: &XmpSidecar,
    target_ns: &str,
    target_local: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    for child_xml in &sidecar.foreign_children {
        if !foreign_child_matches(child_xml, &sidecar.namespaces, target_ns, target_local) {
            continue;
        }
        let wrapped = wrap_foreign_child_xml(child_xml, &sidecar.namespaces);
        let Ok(doc) = Document::parse_with_options(
            &wrapped,
            ParsingOptions {
                allow_dtd: false,
                ..ParsingOptions::default()
            },
        ) else {
            continue;
        };
        let Some(el) = doc.root_element().first_element_child() else {
            continue;
        };
        if let Some(container) = el.children().find(|n| {
            n.is_element()
                && n.tag_name().namespace() == Some(NS_RDF)
                && matches!(n.tag_name().name(), "Seq" | "Bag" | "Alt")
        }) {
            for li in container
                .children()
                .filter(|n| n.is_element() && n.has_tag_name((NS_RDF, "li")))
            {
                let txt: String = li
                    .children()
                    .filter(|c| c.is_text())
                    .filter_map(|c| c.text())
                    .collect();
                let trimmed = txt.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                }
            }
        } else {
            let txt: String = el
                .children()
                .filter(|c| c.is_text())
                .filter_map(|c| c.text())
                .collect();
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

pub(crate) fn extract_foreign_child_text(
    sidecar: &XmpSidecar,
    target_ns: &str,
    target_local: &str,
) -> Option<String> {
    let child_xml = find_foreign_child_xml(sidecar, target_ns, target_local)?;
    let wrapped = wrap_foreign_child_xml(child_xml, &sidecar.namespaces);
    let doc = Document::parse_with_options(
        &wrapped,
        ParsingOptions {
            allow_dtd: false,
            ..ParsingOptions::default()
        },
    )
    .ok()?;
    let el = doc.root_element().first_element_child()?;
    let txt: String = el
        .children()
        .filter(|c| c.is_text())
        .filter_map(|c| c.text())
        .collect();
    let trimmed = txt.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn foreign_scalar_value(sidecar: &XmpSidecar, ns: &str, local: &str) -> Option<String> {
    sidecar
        .foreign_attribute(ns, local)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| extract_foreign_child_text(sidecar, ns, local))
}

pub(crate) fn extract_iptc_from_sidecar(sidecar: &XmpSidecar) -> Option<IptcCore> {
    let rights_marked = foreign_scalar_value(sidecar, NS_XMP_RIGHTS, "Marked").and_then(|v| {
        if v.eq_ignore_ascii_case("true") || v == "1" {
            Some(true)
        } else if v.eq_ignore_ascii_case("false") || v == "0" {
            Some(false)
        } else {
            None
        }
    });
    let iptc = IptcCore {
        city: foreign_scalar_value(sidecar, NS_PHOTOSHOP, "City"),
        state: foreign_scalar_value(sidecar, NS_PHOTOSHOP, "State"),
        country: foreign_scalar_value(sidecar, NS_PHOTOSHOP, "Country"),
        country_code: foreign_scalar_value(sidecar, NS_IPTC_CORE, "CountryCode"),
        credit: foreign_scalar_value(sidecar, NS_PHOTOSHOP, "Credit"),
        source: foreign_scalar_value(sidecar, NS_PHOTOSHOP, "Source"),
        headline: foreign_scalar_value(sidecar, NS_PHOTOSHOP, "Headline"),
        instructions: foreign_scalar_value(sidecar, NS_PHOTOSHOP, "Instructions"),
        rights_marked,
    };
    (iptc != IptcCore::default()).then_some(iptc)
}

pub(crate) fn apply_iptc_to_sidecar(iptc: &IptcCore, sidecar: &mut XmpSidecar) {
    let mut set_ps = |local: &str, val: Option<&str>| {
        if let Some(v) = val
            && !v.trim().is_empty()
        {
            sidecar
                .namespaces
                .entry("photoshop".to_owned())
                .or_insert_with(|| NS_PHOTOSHOP.to_owned());
            remove_foreign_children(sidecar, NS_PHOTOSHOP, local);
            upsert_foreign_attr(
                &mut sidecar.foreign_attrs,
                "photoshop",
                NS_PHOTOSHOP,
                local,
                v.trim(),
            );
        }
    };
    set_ps("City", iptc.city.as_deref());
    set_ps("State", iptc.state.as_deref());
    set_ps("Country", iptc.country.as_deref());
    set_ps("Credit", iptc.credit.as_deref());
    set_ps("Source", iptc.source.as_deref());
    set_ps("Headline", iptc.headline.as_deref());
    set_ps("Instructions", iptc.instructions.as_deref());

    if let Some(cc) = iptc.country_code.as_deref()
        && !cc.trim().is_empty()
    {
        sidecar
            .namespaces
            .entry("Iptc4xmpCore".to_owned())
            .or_insert_with(|| NS_IPTC_CORE.to_owned());
        remove_foreign_children(sidecar, NS_IPTC_CORE, "CountryCode");
        upsert_foreign_attr(
            &mut sidecar.foreign_attrs,
            "Iptc4xmpCore",
            NS_IPTC_CORE,
            "CountryCode",
            cc.trim(),
        );
    }

    if let Some(marked) = iptc.rights_marked {
        sidecar
            .namespaces
            .entry("xmpRights".to_owned())
            .or_insert_with(|| NS_XMP_RIGHTS.to_owned());
        remove_foreign_children(sidecar, NS_XMP_RIGHTS, "Marked");
        upsert_foreign_attr(
            &mut sidecar.foreign_attrs,
            "xmpRights",
            NS_XMP_RIGHTS,
            "Marked",
            if marked { "True" } else { "False" },
        );
    }
}

pub(crate) fn collect_xmp_files_in_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut xmp_paths = Vec::new();
    for entry in WalkDir::new(dir).follow_links(false) {
        let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
        if entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("xmp"))
        {
            xmp_paths.push(entry.path().to_path_buf());
        }
    }
    xmp_paths.sort();
    Ok(xmp_paths)
}

/// Detects active lock files or non-empty WAL/journal files on a directory package (`.lrdata` / `.lrlibrary`).
pub(crate) fn detect_package_locks(pkg_dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let raw_s = pkg_dir.as_os_str().to_string_lossy();
    let s = raw_s.trim_end_matches(['/', '\\']);
    if !s.is_empty() {
        for suffix in ["-lock", ".lock", ".lck"] {
            let cand = PathBuf::from(format!("{s}{suffix}"));
            if cand.exists() {
                found.push(cand);
            }
        }
    }
    if pkg_dir.is_dir() {
        for entry in WalkDir::new(pkg_dir).max_depth(3).follow_links(false) {
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let p = entry.path();
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if name == ".lock"
                || name == "write.lock"
                || name.ends_with(".lock")
                || name.ends_with("-lock")
                || name.ends_with(".lck")
            {
                found.push(p.to_path_buf());
            } else if (name.ends_with("-wal") || name.ends_with("-journal"))
                && let Ok(meta) = fs::metadata(p)
                && meta.len() > 0
            {
                found.push(p.to_path_buf());
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Fails closed if `pkg_dir` has active locks unless `ignore_locks` is true (recording a warning).
pub(crate) fn ensure_package_unlocked(
    pkg_dir: &Path,
    ignore_locks: bool,
    report: &mut ConversionReport,
) -> Result<()> {
    let locks = detect_package_locks(pkg_dir);
    if locks.is_empty() {
        return Ok(());
    }
    let lock_list: Vec<String> = locks
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    if !ignore_locks {
        return Err(CatalogError::Conflict(format!(
            "active package lock(s) detected for '{}': [{}]; close the host application or pass --ignore-locks for a read-only import",
            pkg_dir.display(),
            lock_list.join(", ")
        )));
    }
    report.warnings.push(format!(
        "lock(s) [{}] bypassed via --ignore-locks; reading '{}' strictly read-only",
        lock_list.join(", "),
        pkg_dir.display()
    ));
    Ok(())
}

/// Verifies that `candidate` stays strictly inside `root` (preventing symlink or path-traversal escapes).
pub(crate) fn ensure_path_inside_root(root: &Path, candidate: &Path) -> Result<()> {
    let canon_root = fs::canonicalize(root)
        .map_err(|e| CatalogError::Io(format!("canonicalize root '{}': {e}", root.display())))?;
    let canon_cand = fs::canonicalize(candidate).map_err(|e| {
        CatalogError::Io(format!("canonicalize path '{}': {e}", candidate.display()))
    })?;
    if !canon_cand.starts_with(&canon_root) {
        return Err(CatalogError::InvalidPath(format!(
            "path '{}' escapes package root '{}'",
            candidate.display(),
            root.display()
        )));
    }
    Ok(())
}

/// Returns `true` for standard camera RAW, DNG, and raster image extensions.
pub(crate) fn is_media_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "cr2"
            | "cr3"
            | "nef"
            | "nrw"
            | "arw"
            | "sr2"
            | "srf"
            | "raf"
            | "orf"
            | "rw2"
            | "pef"
            | "dng"
            | "raw"
            | "iiq"
            | "3fr"
            | "fff"
            | "srw"
            | "erf"
            | "mrw"
            | "x3f"
            | "jpg"
            | "jpeg"
            | "png"
            | "tif"
            | "tiff"
            | "heic"
            | "heif"
            | "hif"
            | "webp"
            | "avif"
            | "jxl"
            | "psd"
    )
}

fn hashes_from_decoded_image(img: &DecodedImage) -> Option<(u64, u64)> {
    if img.spec.format.is_planar {
        return None;
    }
    let w = usize::try_from(img.spec.width).ok()?;
    let h = usize::try_from(img.spec.height).ok()?;
    match (img.spec.format.layout, img.spec.format.sample_type) {
        (ChannelLayout::Rgb, SampleType::U8) => compute_perceptual_hashes_rgb8(&img.data, w, h),
        (ChannelLayout::Rgba, SampleType::U8) => compute_perceptual_hashes_rgba8(&img.data, w, h),
        (ChannelLayout::Gray, SampleType::U8) => compute_perceptual_hashes_luma8(&img.data, w, h),
        (ChannelLayout::Rgb, SampleType::U16) if img.data.len().is_multiple_of(2) => {
            let u16s: Vec<u16> = img
                .data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_ne_bytes([c[0], c[1]]))
                .collect();
            compute_perceptual_hashes_rgb16(&u16s, w, h)
        }
        (ChannelLayout::Rgba, SampleType::U16) if img.data.len().is_multiple_of(2) => {
            let u16s: Vec<u16> = img
                .data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_ne_bytes([c[0], c[1]]))
                .collect();
            compute_perceptual_hashes_rgba16(&u16s, w, h)
        }
        (ChannelLayout::Gray, SampleType::U16) if img.data.len().is_multiple_of(2) => {
            let u16s: Vec<u16> = img
                .data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_ne_bytes([c[0], c[1]]))
                .collect();
            compute_perceptual_hashes_luma16(&u16s, w, h)
        }
        _ => None,
    }
}

pub(crate) struct EmbeddedPreviewProbe {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub dhash_64: Option<u64>,
    pub phash_64: Option<u64>,
    pub embedded_xmp: Option<XmpSidecar>,
}

fn find_jpeg_eoi_after_markers(bytes: &[u8], soi: usize) -> Option<usize> {
    let mut pos = soi + 2;
    while pos + 1 < bytes.len() {
        if bytes[pos] != 0xFF {
            return None;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        let marker = bytes[pos];
        pos += 1;
        match marker {
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            0xD9 => return Some(pos),
            0xDA => {
                // Start of Scan: skip SOS header then scan to outer EOI (`0xFF 0xD9`).
                if pos + 2 > bytes.len() {
                    return None;
                }
                let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
                if seg_len < 2 || pos + seg_len > bytes.len() {
                    return None;
                }
                let scan_start = pos + seg_len;
                let eoi_rel = bytes[scan_start..]
                    .windows(2)
                    .position(|w| w == [0xFF, 0xD9])?;
                return Some(scan_start + eoi_rel + 2);
            }
            _ => {
                if pos + 2 > bytes.len() {
                    return None;
                }
                let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
                if seg_len < 2 || pos + seg_len > bytes.len() {
                    return None;
                }
                pos += seg_len;
            }
        }
    }
    None
}

/// Fallback extractor for Smart Preview `.dng` / container files whose primary IFD is lossy-JPEG
/// or stores an embedded JPEG preview and/or embedded XMP packet.
pub(crate) fn extract_embedded_jpeg_hashes_and_xmp(
    path: &Path,
    skip_jpeg_decode: bool,
) -> EmbeddedPreviewProbe {
    const MAX_PREVIEW_SCAN_BYTES: u64 = 32 * 1024 * 1024;
    let empty = EmbeddedPreviewProbe {
        width: None,
        height: None,
        dhash_64: None,
        phash_64: None,
        embedded_xmp: None,
    };
    let Ok(meta) = fs::metadata(path) else {
        return empty;
    };
    if !meta.is_file() || meta.len() > MAX_PREVIEW_SCAN_BYTES {
        return empty;
    }
    let Ok(file) = File::open(path) else {
        return empty;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_PREVIEW_SCAN_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_PREVIEW_SCAN_BYTES
    {
        return empty;
    }

    // Extract optional embedded `<x:xmpmeta ...>...</x:xmpmeta>` packet.
    let embedded_xmp = bytes
        .windows(b"<x:xmpmeta".len())
        .position(|w| w == b"<x:xmpmeta")
        .and_then(|start| {
            let tail = &bytes[start..];
            tail.windows(b"</x:xmpmeta>".len())
                .position(|w| w == b"</x:xmpmeta>")
                .and_then(|end_rel| {
                    let pkt = &tail[..end_rel + b"</x:xmpmeta>".len()];
                    if pkt.len() <= DEFAULT_MAX_XMP_BYTES {
                        std::str::from_utf8(pkt)
                            .ok()
                            .and_then(|s| XmpSidecar::parse(s).ok())
                    } else {
                        None
                    }
                })
        });

    if skip_jpeg_decode {
        return EmbeddedPreviewProbe {
            width: None,
            height: None,
            dhash_64: None,
            phash_64: None,
            embedded_xmp,
        };
    }

    let budget = ResourceBudget {
        max_live_bytes: 64 * 1024 * 1024,
        max_total_bytes: 128 * 1024 * 1024,
        max_pixels: 25_000_000,
        ..ResourceBudget::default()
    };

    // Scan boundedly for embedded JPEG streams (e.g. DNG IFD0/SubIFD lossy JPEG preview or `.lrprev` pyramid levels) and pick the highest-resolution decode.
    let mut best: Option<(u32, u32, u64, u64)> = None;
    let mut idx = 0usize;
    let mut attempts = 0usize;
    while idx + 4 < bytes.len() && attempts < 16 {
        if bytes[idx] == 0xFF && bytes[idx + 1] == 0xD8 && bytes[idx + 2] == 0xFF {
            attempts += 1;
            let end_opt = find_jpeg_eoi_after_markers(&bytes, idx).or_else(|| {
                bytes[idx + 3..]
                    .windows(2)
                    .position(|w| w == [0xFF, 0xD9])
                    .map(|rel| idx + 3 + rel + 2)
            });
            let Some(end) = end_opt else {
                // No EOI anywhere in the remainder of the buffer; stop immediately to avoid O(N^2) rescans.
                break;
            };
            if let Ok(decoded) = decode_jpeg(&bytes[idx..end], &budget)
                && let Some((dhash, phash)) = hashes_from_decoded_image(&decoded)
            {
                let pixels = u64::from(decoded.spec.width) * u64::from(decoded.spec.height);
                let replace =
                    best.is_none_or(|(bw, bh, _, _)| pixels > u64::from(bw) * u64::from(bh));
                if replace {
                    best = Some((decoded.spec.width, decoded.spec.height, dhash, phash));
                }
                idx = end;
            } else {
                idx += 2;
            }
        } else {
            idx += 1;
        }
    }

    match best {
        Some((w, h, dh, ph)) => EmbeddedPreviewProbe {
            width: Some(w),
            height: Some(h),
            dhash_64: Some(dh),
            phash_64: Some(ph),
            embedded_xmp,
        },
        None => EmbeddedPreviewProbe {
            width: None,
            height: None,
            dhash_64: None,
            phash_64: None,
            embedded_xmp,
        },
    }
}
