use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use mudroom_core::{AssetId, CaptureFingerprint, EndpointUri, LocationRole, RelPath};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use walkdir::WalkDir;

use crate::{
    adapter::{
        CatalogExporter, CatalogImporter, ConflictRecord, ConversionDirection, ConversionReport,
        ExportOptions, ExportTarget, FidelityTier, FieldDiagnostic, FolderCollectionPolicy,
        ImportOptions, ImportOutput, ImportSource, ParametricEditPolicy, PreviewImportMode,
        SidecarConflictPolicy, VirtualCopyPolicy,
    },
    common::{
        ImportedAssetInfo, PASSTHROUGH_XMP_FOREIGN_KEY, XmpForeignEnvelope, apply_sidecar_to_state,
        asset_export_rel_path, detect_sqlite_locks, dir_endpoint_uri, ensure_package_unlocked,
        ensure_path_inside_root, export_assets_to_xmp_dir, extract_embedded_jpeg_hashes_and_xmp,
        file_uri_to_local_string, hash_file_blake3, is_media_extension,
        load_best_sidecar_for_asset, make_event, mark_asset_surrogate,
        merge_edit_delta_if_unset_common, normalize_color_label_for_policy, now_unix_ms,
        offline_surrogate_id, open_sqlite_readonly, probe_xmp_paired_media, sanitize_rel_path,
        sqlite_table_columns, sqlite_table_exists, upsert_foreign_attr, write_sqlite_copy_verified,
    },
    crdt::{CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result, read_limited_string},
    matching::{
        MatchOptions, MatchOutcome, enrich_fingerprint_from_xmp, match_fingerprint_against_state,
        missing_fingerprint_fields, probe_media_file,
    },
    model::{
        Asset, AssetKey, CollectionId, CollectionRole, ColorLabel, CropRect, CurvePoint, EditDelta,
        FaceRegion, Flag, GpsCoords, LinkActionKind, LinkSuggestion, LinkSuggestionStatus,
        LocationBinding, Orientation, PairKey, PairKind, PersonId, Rating, RegionId, RegionKind,
        RegionRect, RegionSubject, SmartPredicate, TagPath, TagProvenance, Variant, VariantId,
        VariantRef, truncate_clean_text,
    },
    xmp::{
        DEFAULT_MAX_XMP_BYTES, SidecarNaming, XmpSidecar, resolve_sidecars_for_asset,
        sidecar_rel_path,
    },
};

/// Adobe Camera Raw Settings XMP namespace (`crs:`).
pub const NS_CRS: &str = "http://ns.adobe.com/camera-raw-settings/1.0/";

/// Bidirectional adapter for **Adobe Lightroom** (`.lrcat` + `.lrdata` Smart Previews,
/// Cloud `.lrlibrary` packages, Adobe Downloader/Takeout folder+XMP trees, and `<stem>.xmp` `crs:` sidecars).
#[derive(Debug, Default, Clone, Copy)]
pub struct LightroomAdapter;

#[derive(Debug, Clone)]
struct LrRootFolder {
    abs_path: Option<PathBuf>,
    rel_path_from_cat: Option<String>,
    name: String,
}

#[derive(Debug, Clone)]
struct LrFolder {
    id_local: i64,
    root_folder: i64,
    path_from_root: String,
}

#[derive(Debug, Clone)]
struct LrFileRow {
    id_local: i64,
    id_global: String,
    folder: i64,
    base_name: String,
    extension: String,
    idx_filename: String,
}

#[derive(Debug, Clone)]
struct LrImageRow {
    id_local: i64,
    id_global: String,
    root_file: i64,
    master_image: Option<i64>,
    copy_name: Option<String>,
    rating: Option<f64>,
    pick: Option<f64>,
    color_labels: Option<String>,
    file_format: Option<String>,
    orientation: Option<String>,
    capture_time: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct LrExifMeta {
    camera_make: Option<String>,
    camera_model: Option<String>,
    lens: Option<String>,
    gps: Option<GpsCoords>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LrDevelopSnapshot {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
}

impl CatalogImporter for LightroomAdapter {
    fn format_id(&self) -> &'static str {
        "lightroom"
    }

    fn import(&self, source: &ImportSource, opts: &ImportOptions) -> Result<ImportOutput> {
        let mut report = ConversionReport::new(
            CatalogImporter::format_id(self),
            ConversionDirection::Import,
            false,
        );
        report.attach_policy(&opts.policy);

        let path = match source {
            ImportSource::Path(p) => p.as_path(),
            ImportSource::Sidecars(_) | ImportSource::Bytes { .. } | ImportSource::Uri(_) => {
                return Err(CatalogError::invalid_field(
                    "source",
                    "lightroom adapter import requires a local Path to a .lrcat, .lrlibrary, .lrdata, or directory",
                ));
            }
        };

        if !path.exists() {
            return Err(CatalogError::NotFound(format!(
                "Lightroom source '{}' does not exist",
                path.display()
            )));
        }

        if path.is_file() {
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("xmp"))
            {
                let mut xmp_out = crate::adapter::XmpSidecarAdapter.import(source, opts)?;
                xmp_out.report.adapter_id = CatalogImporter::format_id(self).to_owned();
                parse_crs_into_state_from_xmp_file(
                    path,
                    &mut xmp_out.state,
                    opts,
                    &mut xmp_out.report,
                )?;
                return Ok(xmp_out);
            }
            if is_lrlibrary_metadata_file(path)
                && let Some(pkg_root) = find_enclosing_lrlibrary_root(path)
            {
                return import_lrlibrary_dir(&pkg_root, opts, &mut report);
            }
            let (conn, _snap_guard) = open_sqlite_readonly(path, opts.ignore_locks, &mut report)?;
            return import_lrcat_conn(&conn, path, opts, &mut report);
        }

        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lrlibrary"))
        {
            return import_lrlibrary_dir(path, opts, &mut report);
        }

        if let Some(db_path) = find_lrcat_in_dir(path)? {
            let (conn, _snap_guard) =
                open_sqlite_readonly(&db_path, opts.ignore_locks, &mut report)?;
            return import_lrcat_conn(&conn, &db_path, opts, &mut report);
        }

        if is_lrdata_dir(path) {
            return import_lrdata_standalone(path, opts, &mut report);
        }

        if let Some(child_lib) = find_child_dir_with_ext(path, "lrlibrary")? {
            return import_lrlibrary_dir(&child_lib, opts, &mut report);
        }

        if is_lrlibrary_dir(path) {
            return import_lrlibrary_dir(path, opts, &mut report);
        }

        if let Some(child_lrdata) = find_child_lrdata_when_no_downloader_media(path)? {
            return import_lrdata_standalone(&child_lrdata, opts, &mut report);
        }

        let mut state = CatalogState::new(opts.catalog_id.clone())?;
        import_lightroom_downloader_into_state(path, &mut state, opts, &mut report)?;
        Ok(ImportOutput { state, report })
    }
}

fn is_adobe_package_export_target(path: &Path) -> bool {
    path.ancestors().any(|anc| {
        anc.extension().is_some_and(|e| {
            e.eq_ignore_ascii_case("lrlibrary")
                || e.eq_ignore_ascii_case("lrdata")
                || e.eq_ignore_ascii_case("mcat")
        }) || anc
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("managed catalog.mcat"))
    })
}

impl CatalogExporter for LightroomAdapter {
    fn format_id(&self) -> &'static str {
        "lightroom"
    }

    fn export(
        &self,
        catalog: &CatalogState,
        target: &ExportTarget,
        opts: &ExportOptions,
    ) -> Result<ConversionReport> {
        let dry_run = opts.dry_run || matches!(target, ExportTarget::DryRun);
        let mut report = ConversionReport::new(
            CatalogExporter::format_id(self),
            ConversionDirection::Export,
            dry_run,
        );
        report.attach_policy(&opts.policy);

        match target {
            ExportTarget::DryRun => {
                let mut eff = opts.clone();
                eff.dry_run = true;
                let _ = export_lightroom_xmp_dir(catalog, None, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(path) if is_adobe_package_export_target(path) => {
                Err(CatalogError::Conflict(format!(
                    "refusing to write into Adobe package path '{}'; export to a folder or .lrcat copy instead",
                    path.display()
                )))
            }
            ExportTarget::Path(path) if is_lrcat_path(path) => {
                if !opts.allow_db_copy_write && !dry_run {
                    return Err(CatalogError::Conflict(
                        "direct .lrcat SQLite export requires ExportOptions::allow_db_copy_write = true (preview with --dry-run first)"
                            .to_owned(),
                    ));
                }
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_lrcat_copy(catalog, path, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(dir) => {
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                let _ = export_lightroom_xmp_dir(catalog, Some(dir), &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Uri(_) => Err(CatalogError::invalid_field(
                "target",
                "lightroom adapter expects a local Path (.lrcat or directory) or DryRun",
            )),
        }
    }
}

fn is_lrcat_path(p: &Path) -> bool {
    p.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lrcat"))
}

fn find_lrcat_in_dir(dir: &Path) -> Result<Option<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_file() && is_lrcat_path(&p) {
            found.push(p);
        }
    }
    found.sort();
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.into_iter().next()),
        n => Err(CatalogError::Conflict(format!(
            "found {n} .lrcat files in '{}'; specify the target .lrcat path explicitly",
            dir.display()
        ))),
    }
}

fn find_child_dir_with_ext(dir: &Path, ext: &str) -> Result<Option<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
            found.push(p);
        }
    }
    found.sort();
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.into_iter().next()),
        n => Err(CatalogError::Conflict(format!(
            "found {n} .{ext} packages in '{}'; specify the target package path explicitly",
            dir.display()
        ))),
    }
}

fn is_lrdata_dir(path: &Path) -> bool {
    path.is_dir()
        && (path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lrdata"))
            || path.join("root-pixels.db").is_file()
            || path.join("previews.db").is_file())
}

fn find_child_lrdata_when_no_downloader_media(dir: &Path) -> Result<Option<PathBuf>> {
    let mut lrdatas = Vec::new();
    let mut has_root_media_or_xmp = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir()
            && p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("lrdata"))
        {
            let name_low = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !name_low.contains("helper")
                && (name_low.contains("smart")
                    || name_low.contains("previews")
                    || p.join("root-pixels.db").is_file()
                    || p.join("previews.db").is_file())
            {
                lrdatas.push(p);
            }
        } else if p.is_file()
            && let Some(ext) = p.extension().and_then(|e| e.to_str())
            && (ext.eq_ignore_ascii_case("xmp") || is_media_extension(ext))
        {
            has_root_media_or_xmp = true;
        }
    }
    if has_root_media_or_xmp || is_lightroom_downloader_split_tree(dir) {
        return Ok(None);
    }
    lrdatas.sort();
    match lrdatas.len() {
        0 => Ok(None),
        1 => Ok(lrdatas.into_iter().next()),
        n => Err(CatalogError::Conflict(format!(
            "found {n} .lrdata Preview packages in '{}'; specify the target .lrdata path explicitly",
            dir.display()
        ))),
    }
}

struct ProbedSmartPreview {
    binding: LocationBinding,
    fingerprint: CaptureFingerprint,
    embedded_xmp: Option<XmpSidecar>,
}

struct ProbedStandardPreview {
    binding: LocationBinding,
    fingerprint: CaptureFingerprint,
}

fn import_lrcat_conn(
    conn: &Connection,
    db_path: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    if !sqlite_table_exists(conn, "Adobe_images") || !sqlite_table_exists(conn, "AgLibraryFile") {
        return Err(CatalogError::InvalidField {
            field: "lrcat".to_owned(),
            detail: format!(
                "'{}' is missing required Lightroom tables (Adobe_images / AgLibraryFile)",
                db_path.display()
            ),
        });
    }

    let catalog_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let sp_index = if opts.previews.include_smart() {
        load_smart_preview_index(catalog_dir, db_path, opts.ignore_locks, report)?
    } else {
        SmartPreviewIndex::default()
    };
    let std_prev_index = if opts.previews.include_standard() {
        load_standard_preview_index(catalog_dir, db_path, opts.ignore_locks, report)?
    } else {
        StandardPreviewIndex::default()
    };
    let roots = load_root_folders(conn, catalog_dir)?;
    let folders = load_folders(conn)?;
    let files = load_files(conn)?;
    let images = load_images(conn)?;
    let exif_map = load_exif_map(conn)?;
    let iptc_map = load_iptc_map(conn)?;
    let xmp_blob_map = load_additional_xmp(conn)?;
    let keywords = load_keywords(conn)?;
    let image_keywords = load_image_keywords(conn)?;
    let faces_by_image = load_lr_faces(conn, &keywords)?;
    let stack_map = load_stacks(conn)?;
    let develop_snapshots = load_develop_snapshots(conn)?;
    let develop_settings = load_develop_settings(conn)?;

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    // Map `Adobe_images.id_local` -> `(AssetId, VariantId)` so collections can reference exact variants.
    let mut image_id_to_ref: BTreeMap<i64, VariantRef> = BTreeMap::new();

    struct ResolvedFile {
        asset_id: AssetId,
        is_surrogate: bool,
        external_id: Option<String>,
        rel_path: RelPath,
        endpoint_uri: EndpointUri,
        present: bool,
        byte_len: Option<u64>,
        format: Option<String>,
        stem_dir_key: (i64, String),
        disk_sidecar: Option<(RelPath, XmpSidecar)>,
        original_fp: CaptureFingerprint,
        smart_preview: Option<ProbedSmartPreview>,
        standard_preview: Option<ProbedStandardPreview>,
    }

    let mut resolved_files: BTreeMap<i64, ResolvedFile> = BTreeMap::new();
    let mut stem_counts: BTreeMap<(i64, String), usize> = BTreeMap::new();
    let mut images_by_root_file: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for img in images.values() {
        images_by_root_file
            .entry(img.root_file)
            .or_default()
            .push(img.id_local);
    }

    for file in files.values() {
        let folder = folders.get(&file.folder);
        let root = folder.and_then(|f| roots.get(&f.root_folder));
        let root_disk = root.and_then(|r| resolve_root_disk_dir(catalog_dir, r));
        let root_uri = match root_disk.as_deref() {
            Some(dir) => dir_endpoint_uri(dir)?,
            None => {
                let fallback_name = root.map_or("lightroom-root", |r| r.name.as_str());
                let safe_dir = catalog_dir.join(fallback_name);
                dir_endpoint_uri(&safe_dir)?
            }
        };

        let folder_rel = folder.map_or("", |f| f.path_from_root.as_str());
        let file_name = if !file.idx_filename.is_empty() {
            file.idx_filename.clone()
        } else if file.extension.is_empty() {
            file.base_name.clone()
        } else {
            format!("{}.{}", file.base_name, file.extension)
        };
        let combined_rel = if folder_rel.trim_matches('/').is_empty() {
            file_name.clone()
        } else {
            format!("{}/{}", folder_rel.trim_matches('/'), file_name)
        };
        let rel_path = sanitize_rel_path(&combined_rel)?;
        let disk_path = root_disk.as_deref().map(|d| d.join(rel_path.as_str()));

        let (present, byte_len, physical_id, original_fp) =
            match disk_path.as_ref().filter(|p| p.is_file()) {
                Some(p) => {
                    if let Ok(probed) = probe_media_file(p, root_disk.as_deref()) {
                        (
                            true,
                            Some(probed.byte_len),
                            Some(probed.asset_id),
                            probed.fingerprint,
                        )
                    } else {
                        let (id, len) = hash_file_blake3(p)?;
                        (true, Some(len), Some(id), CaptureFingerprint::default())
                    }
                }
                None => (false, None, None, CaptureFingerprint::default()),
            };

        let sidecar_xmp = load_best_sidecar_for_lr_file(
            &rel_path,
            disk_path.as_deref(),
            physical_id,
            &opts.policy,
            report,
        )?;

        let (asset_id, is_surrogate) = match (
            physical_id,
            sidecar_xmp.as_ref().and_then(|(_, s)| s.asset_id),
        ) {
            (Some(id), _) => (id, false),
            (None, Some(id)) => (id, false),
            (None, None) => {
                let db_asset_id = images_by_root_file
                    .get(&file.id_local)
                    .and_then(|img_ids| {
                        img_ids.iter().find_map(|id| {
                            xmp_blob_map
                                .get(id)
                                .and_then(|xml| XmpSidecar::parse(xml).ok())
                                .and_then(|s| s.asset_id)
                        })
                    })
                    .or_else(|| {
                        file.id_global
                            .strip_prefix("mr-file-")
                            .and_then(|hex| AssetId::from_hex(hex).ok())
                    });
                if let Some(id) = db_asset_id {
                    (id, false)
                } else {
                    let surrogate_key = if !file.id_global.is_empty() {
                        format!("{}:{rel_path}", file.id_global)
                    } else {
                        rel_path.to_string()
                    };
                    let id = offline_surrogate_id("lrcat", &surrogate_key);
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: "mudroom:Blake3".to_owned(),
                        asset_id: Some(id),
                        path: Some(rel_path.to_string()),
                        message: "original media offline on disk; assigned deterministic offline surrogate ID until bytes are materialized".to_owned(),
                    });
                    (id, true)
                }
            }
        };

        let img_ids = images_by_root_file
            .get(&file.id_local)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let img_uuids: Vec<&str> = img_ids
            .iter()
            .filter_map(|id| images.get(id).map(|im| im.id_global.as_str()))
            .filter(|s| !s.is_empty())
            .collect();
        let smart_preview = sp_index
            .find_for_file(&file.id_global, &img_uuids)
            .map(|entry| probe_smart_preview_entry(&sp_index, entry))
            .transpose()?;
        let standard_preview = std_prev_index
            .find_for_file(&file.id_global, &img_uuids, img_ids)
            .map(|entry| probe_standard_preview_entry(&std_prev_index, entry))
            .transpose()?;

        let stem_key = (file.folder, file.base_name.to_ascii_lowercase());
        *stem_counts.entry(stem_key.clone()).or_default() += 1;

        let format = (!file.extension.is_empty()).then(|| file.extension.to_ascii_uppercase());
        let external_id = (!file.id_global.is_empty()).then(|| file.id_global.clone());
        resolved_files.insert(
            file.id_local,
            ResolvedFile {
                asset_id,
                is_surrogate,
                external_id,
                rel_path,
                endpoint_uri: root_uri,
                present,
                byte_len,
                format,
                stem_dir_key: stem_key,
                disk_sidecar: sidecar_xmp,
                original_fp,
                smart_preview,
                standard_preview,
            },
        );
    }

    // Group images so masters apply first and virtual copies attach under the master's AssetId.
    let mut ordered_images: Vec<&LrImageRow> = images.values().collect();
    ordered_images.sort_by_key(|img| (img.master_image.is_some(), img.id_local));

    let mut folder_collections: BTreeMap<i64, CollectionId> = BTreeMap::new();

    for img in ordered_images {
        let Some(rf) = resolved_files.get(&img.root_file) else {
            report.warnings.push(format!(
                "skipping Adobe_images id_local={} referencing missing AgLibraryFile {}",
                img.id_local, img.root_file
            ));
            continue;
        };
        let asset_id = rf.asset_id;
        let is_master = img.master_image.is_none();
        let variant_id = if is_master {
            VariantId::master()
        } else {
            let raw_id = format!("vc-{}", img.id_local);
            VariantId::parse(&raw_id)?
        };
        image_id_to_ref.insert(
            img.id_local,
            VariantRef {
                asset_id,
                variant_id: variant_id.clone(),
            },
        );

        let is_pair = stem_counts.get(&rf.stem_dir_key).copied().unwrap_or(0) > 1;
        let pair_key = if is_pair {
            let (stem, _) = rf.rel_path.stem_and_ext();
            Some(PairKey {
                kind: PairKind::RawJpeg,
                stem: stem.to_owned(),
                capture_time: img.capture_time.clone(),
                camera_serial: None,
                group_id: stack_map
                    .get(&img.id_local)
                    .map(|sid| format!("lr-stack-{sid}")),
            })
        } else {
            stack_map.get(&img.id_local).map(|sid| {
                let (stem, _) = rf.rel_path.stem_and_ext();
                PairKey {
                    kind: PairKind::Bracket,
                    stem: stem.to_owned(),
                    capture_time: img.capture_time.clone(),
                    camera_serial: None,
                    group_id: Some(format!("lr-stack-{sid}")),
                }
            })
        };

        // Load sidecar XML (reusing cached disk sidecar for master, and per-image `Adobe_AdditionalMetadata` for VCs).
        let disk_sidecar = if is_master {
            rf.disk_sidecar.as_ref()
        } else {
            None
        };
        let db_sidecar = xmp_blob_map
            .get(&img.id_local)
            .map(|xml| XmpSidecar::parse(xml))
            .transpose()?;
        let sp_sidecar = if is_master {
            rf.smart_preview
                .as_ref()
                .and_then(|sp| sp.embedded_xmp.as_ref())
        } else {
            None
        };

        let mut merged_sidecar = if is_master {
            let mut base = match (disk_sidecar, db_sidecar.as_ref()) {
                (Some((_, disk)), Some(db)) => {
                    let mut combined = disk.clone();
                    if let Some(env) = XmpForeignEnvelope::from_sidecar(db) {
                        env.apply_to_sidecar(&mut combined);
                    }
                    combined
                }
                (Some((_, disk)), None) => disk.clone(),
                (None, Some(db)) => db.clone(),
                (None, None) => XmpSidecar::default(),
            };
            if let Some(sp_xmp) = sp_sidecar {
                if base.metadata.capture_time.is_none() {
                    base.metadata
                        .capture_time
                        .clone_from(&sp_xmp.metadata.capture_time);
                }
                if base.metadata.camera_make.is_none() {
                    base.metadata
                        .camera_make
                        .clone_from(&sp_xmp.metadata.camera_make);
                }
                if base.metadata.camera_model.is_none() {
                    base.metadata
                        .camera_model
                        .clone_from(&sp_xmp.metadata.camera_model);
                }
                if let Some(env) = XmpForeignEnvelope::from_sidecar(sp_xmp) {
                    env.apply_to_sidecar(&mut base);
                }
            }
            base
        } else {
            db_sidecar.unwrap_or_default()
        };

        let sidecar_rel = disk_sidecar.map(|(r, _)| r.clone());

        if is_master {
            // Authoritative `.lrcat` values override/merge cleanly onto metadata.
            if let Some(r_val) = img.rating {
                let r_i8 = r_val.round() as i8;
                if (-1..=5).contains(&r_i8) {
                    merged_sidecar.metadata.rating = Rating::new(r_i8)?;
                }
            }
            if let Some(p_val) = img.pick {
                let p_i = p_val.round() as i64;
                merged_sidecar.metadata.flag = match p_i {
                    1 => Flag::Pick,
                    -1 => Flag::Reject,
                    _ => Flag::None,
                };
                if opts.include_lossless_diagnostics && p_i != 0 {
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Lossless,
                        field: "Adobe_images.pick".to_owned(),
                        asset_id: Some(asset_id),
                        path: Some(rf.rel_path.to_string()),
                        message: format!("imported Lightroom pick={p_i} losslessly"),
                    });
                }
            }
            if let Some(ref lbl) = img.color_labels
                && !lbl.trim().is_empty()
            {
                merged_sidecar.metadata.color_label = normalize_color_label_for_policy(
                    lbl,
                    opts.policy.color_labels,
                    false,
                    report,
                    Some(asset_id),
                    "Adobe_images.colorLabels",
                )?;
            }
            if merged_sidecar.metadata.capture_time.is_none() {
                merged_sidecar.metadata.capture_time = img.capture_time.clone();
            }
            if merged_sidecar.metadata.orientation.is_none()
                && let Some(ref ori) = img.orientation
                && let Some(parsed) = parse_lr_orientation(ori)
            {
                merged_sidecar.metadata.orientation = Some(parsed);
            }
            if let Some(exif) = exif_map.get(&img.id_local) {
                if merged_sidecar.metadata.camera_make.is_none() {
                    merged_sidecar.metadata.camera_make = exif.camera_make.clone();
                }
                if merged_sidecar.metadata.camera_model.is_none() {
                    merged_sidecar.metadata.camera_model = exif.camera_model.clone();
                }
                if merged_sidecar.metadata.lens.is_none() {
                    merged_sidecar.metadata.lens = exif.lens.clone();
                }
                if merged_sidecar.metadata.gps.is_none() {
                    merged_sidecar.metadata.gps = exif.gps;
                }
            }
            if let Some(iptc) = iptc_map.get(&img.id_local) {
                if merged_sidecar.metadata.description.is_none() {
                    merged_sidecar.metadata.description = iptc.caption.clone();
                }
                if merged_sidecar.metadata.rights.is_none() {
                    merged_sidecar.metadata.rights = iptc.copyright.clone();
                }
            }

            if let Some(kw_ids) = image_keywords.get(&img.id_local) {
                for kid in kw_ids {
                    if let Some(tp) = resolve_keyword_path(*kid, &keywords)? {
                        merged_sidecar.metadata.tags.insert(tp);
                    }
                }
            }

            let location = LocationBinding {
                endpoint_uri: rf.endpoint_uri.clone(),
                rel_path: rf.rel_path.clone(),
                role: LocationRole::Original,
                present: rf.present,
                byte_len: rf.byte_len,
                mtime_ns: None,
                sidecar_path: sidecar_rel,
                sidecar_blake3: None,
            };

            let format = rf.format.clone().or_else(|| img.file_format.clone());

            let is_new = !state.assets.contains_key(&AssetKey(asset_id));
            apply_sidecar_to_state(
                &mut state,
                &mut clock,
                now_ms,
                ImportedAssetInfo {
                    asset_id,
                    byte_len: rf.byte_len,
                    format,
                    pair_key,
                    location: Some(location),
                },
                &merged_sidecar,
            )?;
            if rf.is_surrogate {
                mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
            }
            if let Some(ref sp) = rf.smart_preview {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::UpsertLocation {
                        asset_id,
                        binding: sp.binding.clone(),
                    },
                )?;
                state.apply_event(&ev)?;
                if opts.include_lossless_diagnostics {
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Lossless,
                        field: "SmartPreview".to_owned(),
                        asset_id: Some(asset_id),
                        path: Some(sp.binding.rel_path.to_string()),
                        message: "attached Lightroom .lrdata Smart Preview DNG as LocationRole::SmartPreview".to_owned(),
                    });
                }
            }
            if let Some(ref stdp) = rf.standard_preview {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::UpsertLocation {
                        asset_id,
                        binding: stdp.binding.clone(),
                    },
                )?;
                state.apply_event(&ev)?;
                if opts.include_lossless_diagnostics {
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Lossless,
                        field: "StandardPreview".to_owned(),
                        asset_id: Some(asset_id),
                        path: Some(stdp.binding.rel_path.to_string()),
                        message: "attached Lightroom Previews.lrdata JPEG pyramid as LocationRole::PreviewCache".to_owned(),
                    });
                }
            }
            let mut fp = CaptureFingerprint {
                original_filename: Some(rf.rel_path.file_name().to_owned()),
                camera_make: merged_sidecar.metadata.camera_make.clone(),
                camera_model: merged_sidecar.metadata.camera_model.clone(),
                external_id: rf.external_id.clone(),
                ..CaptureFingerprint::default()
            };
            if let Some(ref ct) = merged_sidecar.metadata.capture_time {
                fp.set_capture_time_str(ct);
            }
            enrich_fingerprint_from_xmp(&mut fp, &merged_sidecar);
            fp.merge_missing(&rf.original_fp);
            if let Some(ref sp) = rf.smart_preview {
                fp.merge_missing(&sp.fingerprint);
            }
            if let Some(ref stdp) = rf.standard_preview {
                fp.merge_missing(&stdp.fingerprint);
            }
            fp.sanitize();
            if !fp.is_empty() {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetCaptureFingerprint {
                        asset_id,
                        fingerprint: fp,
                    },
                )?;
                state.apply_event(&ev)?;
            }
            if let Some(faces) = faces_by_image.get(&img.id_local) {
                for face in faces {
                    if let RegionSubject::Named(ref pid) = face.subject
                        && let Some(ref dn) = face.display_name
                    {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::UpsertPerson {
                                person_id: pid.clone(),
                                display_name: Some(dn.clone()),
                                cover_region: None,
                                hidden: None,
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    let mut region = face.clone();
                    if matches!(region.provenance, TagProvenance::Human { .. }) {
                        region.provenance = TagProvenance::Human {
                            actor_id: opts.actor_id.clone(),
                        };
                    }
                    let ev = make_event(
                        &mut clock,
                        now_ms,
                        CatalogOp::UpsertFaceRegion { asset_id, region },
                    )?;
                    state.apply_event(&ev)?;
                }
            }
            report.assets_processed += 1;
            if is_new {
                report.assets_created += 1;
            } else {
                report.assets_updated += 1;
            }
        }

        // Build/apply variant (master or virtual copy) + `crs:` parametric edit mapping + develop snapshots/settings.
        let mut edit_delta = merged_sidecar.edit_delta.clone().unwrap_or_default();
        let mut crs_passthrough = extract_crs_passthrough(&merged_sidecar)?;
        if opts.policy.parametric_edits
            == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough
            && let Some(parsed_crs) = parse_crs_from_sidecar(&merged_sidecar)?
        {
            merge_edit_delta_if_unset_common(&mut edit_delta, &parsed_crs);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "crs:*".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rf.rel_path.to_string()),
                message: "mapped Lightroom crs: global sliders/crop to approximate EditDelta"
                    .to_owned(),
            });
        }
        let dev_settings_raw = develop_settings.get(&img.id_local);
        if let Some(raw_dev) = dev_settings_raw
            && opts.policy.parametric_edits
                == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough
            && let Some(parsed_dev) = parse_lr_lua_develop_settings(raw_dev)?
        {
            merge_edit_delta_if_unset_common(&mut edit_delta, &parsed_dev);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "Adobe_imageDevelopSettings".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rf.rel_path.to_string()),
                message: "mapped Lightroom .lrcat develop settings to approximate EditDelta"
                    .to_owned(),
            });
        }
        if !crs_passthrough.is_empty() {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "crs:passthrough".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rf.rel_path.to_string()),
                message: "preserved unmapped/full crs: XMP attributes & subtrees verbatim"
                    .to_owned(),
            });
        }
        let snaps = develop_snapshots.get(&img.id_local);

        // Ensure variant is recorded if it's a virtual copy or has edits/passthrough/foreign XML/snapshots.
        let foreign_env =
            XmpForeignEnvelope::from_sidecar(&merged_sidecar).filter(|e| !e.is_empty());
        if !is_master
            || !edit_delta.is_empty()
            || !crs_passthrough.is_empty()
            || foreign_env.is_some()
            || snaps.is_some()
            || dev_settings_raw.is_some()
        {
            let mut foreign_passthrough = state
                .get_asset(asset_id)
                .and_then(|a| {
                    a.variants
                        .get(&variant_id)
                        .map(|v| v.foreign_passthrough.clone())
                })
                .unwrap_or_default();
            if !crs_passthrough.is_empty() {
                foreign_passthrough.insert("crs".to_owned(), std::mem::take(&mut crs_passthrough));
            }
            if let Some(env) = foreign_env {
                foreign_passthrough.insert(
                    PASSTHROUGH_XMP_FOREIGN_KEY.to_owned(),
                    serde_json::to_string(&env)?,
                );
            }
            if let Some(snap_list) = snaps {
                foreign_passthrough.insert(
                    "lr_develop_snapshots".to_owned(),
                    serde_json::to_string(snap_list)?,
                );
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "Adobe_libraryImageDevelopSnapshot".to_owned(),
                    asset_id: Some(asset_id),
                    path: Some(rf.rel_path.to_string()),
                    message: format!(
                        "preserved {} Lightroom develop snapshot(s) as passthrough",
                        snap_list.len()
                    ),
                });
            }
            if let Some(raw_dev) = dev_settings_raw {
                foreign_passthrough.insert("lr_develop_settings".to_owned(), raw_dev.clone());
            }
            let variant = Variant {
                id: variant_id.clone(),
                name: img.copy_name.clone(),
                is_master,
                look_profile_id: merged_sidecar.look_profile_id.clone(),
                edit_delta,
                foreign_passthrough,
            };
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertVariant {
                    asset_id,
                    variant,
                    base_revs: Vec::new(),
                },
            )?;
            state.apply_event(&ev)?;
        }

        if opts.policy.folders_vs_collections == FolderCollectionPolicy::MirrorFoldersAsCollections
            && let Some(file_row) = files.get(&img.root_file)
            && let Some(folder) = folders.get(&file_row.folder)
        {
            let col_id = if let Some(cid) = folder_collections.get(&folder.id_local) {
                cid.clone()
            } else {
                let cid = CollectionId::parse(&format!("lr-folder-{}", folder.id_local))?;
                let name = folder
                    .path_from_root
                    .trim_matches('/')
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Root")
                    .to_owned();
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::UpsertCollection {
                        id: cid.clone(),
                        name,
                        parent_id: None,
                        role: CollectionRole::Set,
                        sort_order: folder.id_local,
                        smart_query: None,
                    },
                )?;
                state.apply_event(&ev)?;
                folder_collections.insert(folder.id_local, cid.clone());
                report.collections_processed += 1;
                cid
            };
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::AddCollectionItem {
                    collection_id: col_id,
                    item: VariantRef {
                        asset_id,
                        variant_id,
                    },
                    order_key: img.id_local as f64,
                },
            )?;
            state.apply_event(&ev)?;
        }
    }

    // Import Collections, Collection Sets, Smart Collections, and Published Collections.
    import_lr_collections(
        conn,
        &image_id_to_ref,
        &mut state,
        &mut clock,
        now_ms,
        report,
    )?;

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn load_best_sidecar_for_lr_file(
    rel_path: &RelPath,
    disk_path: Option<&Path>,
    asset_id: Option<AssetId>,
    policy: &crate::adapter::ConversionPolicy,
    report: &mut ConversionReport,
) -> Result<Option<(RelPath, XmpSidecar)>> {
    let Some(media_path) = disk_path else {
        return Ok(None);
    };
    let Some(parent_dir) = media_path.parent() else {
        return Ok(None);
    };
    load_best_sidecar_for_asset(parent_dir, rel_path, asset_id, policy, report)
}

fn load_root_folders(conn: &Connection, catalog_dir: &Path) -> Result<BTreeMap<i64, LrRootFolder>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgLibraryRootFolder") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "AgLibraryRootFolder");
    let has_abs = cols.contains("absolutePath");
    let has_rel = cols.contains("relativePathFromCatalog");
    let has_name = cols.contains("name");

    let sql = format!(
        "SELECT id_local, {}, {}, {} FROM AgLibraryRootFolder",
        if has_abs { "absolutePath" } else { "NULL" },
        if has_rel {
            "relativePathFromCatalog"
        } else {
            "NULL"
        },
        if has_name { "name" } else { "''" },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query AgLibraryRootFolder: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            let id_local: i64 = row.get(0)?;
            let abs: Option<String> = row.get(1)?;
            let rel: Option<String> = row.get(2)?;
            let name: Option<String> = row.get(3)?;
            Ok((id_local, abs, rel, name))
        })
        .map_err(|e| CatalogError::Io(format!("read AgLibraryRootFolder: {e}")))?;

    for r in rows {
        let (id_local, abs, rel, name) =
            r.map_err(|e| CatalogError::Io(format!("row AgLibraryRootFolder: {e}")))?;
        let abs_path = abs
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| rel.as_deref().map(|rp| catalog_dir.join(rp)));
        map.insert(
            id_local,
            LrRootFolder {
                abs_path,
                rel_path_from_cat: rel,
                name: name.unwrap_or_else(|| format!("root-{id_local}")),
            },
        );
    }
    Ok(map)
}

fn resolve_root_disk_dir(catalog_dir: &Path, root: &LrRootFolder) -> Option<PathBuf> {
    if let Some(ref rel) = root.rel_path_from_cat {
        let candidate = catalog_dir.join(rel);
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    if let Some(ref abs) = root.abs_path
        && abs.is_dir()
    {
        return Some(abs.clone());
    }
    if let Some(ref rel) = root.rel_path_from_cat {
        return Some(catalog_dir.join(rel));
    }
    root.abs_path.clone()
}

fn load_folders(conn: &Connection) -> Result<BTreeMap<i64, LrFolder>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgLibraryFolder") {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare("SELECT id_local, rootFolder, pathFromRoot FROM AgLibraryFolder")
        .map_err(|e| CatalogError::Io(format!("query AgLibraryFolder: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(LrFolder {
                id_local: row.get(0)?,
                root_folder: row.get(1)?,
                path_from_root: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            })
        })
        .map_err(|e| CatalogError::Io(format!("read AgLibraryFolder: {e}")))?;
    for r in rows {
        let f = r.map_err(|e| CatalogError::Io(format!("row AgLibraryFolder: {e}")))?;
        map.insert(f.id_local, f);
    }
    Ok(map)
}

fn load_files(conn: &Connection) -> Result<BTreeMap<i64, LrFileRow>> {
    let mut map = BTreeMap::new();
    let cols = sqlite_table_columns(conn, "AgLibraryFile");
    let sql = format!(
        "SELECT id_local, {}, folder, {}, {}, {} FROM AgLibraryFile",
        if cols.contains("id_global") {
            "id_global"
        } else {
            "''"
        },
        if cols.contains("baseName") {
            "baseName"
        } else {
            "''"
        },
        if cols.contains("extension") {
            "extension"
        } else {
            "''"
        },
        if cols.contains("idx_filename") {
            "idx_filename"
        } else {
            "''"
        },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query AgLibraryFile: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(LrFileRow {
                id_local: row.get(0)?,
                id_global: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                folder: row.get(2)?,
                base_name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                extension: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                idx_filename: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            })
        })
        .map_err(|e| CatalogError::Io(format!("read AgLibraryFile: {e}")))?;
    for r in rows {
        let f = r.map_err(|e| CatalogError::Io(format!("row AgLibraryFile: {e}")))?;
        map.insert(f.id_local, f);
    }
    Ok(map)
}

fn load_images(conn: &Connection) -> Result<BTreeMap<i64, LrImageRow>> {
    let mut map = BTreeMap::new();
    let cols = sqlite_table_columns(conn, "Adobe_images");
    let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
    let sql = format!(
        "SELECT id_local, rootFile, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM Adobe_images",
        if cols.contains("id_global") {
            "id_global"
        } else {
            "''"
        },
        opt("masterImage"),
        opt("copyName"),
        opt("rating"),
        opt("pick"),
        opt("colorLabels"),
        opt("fileFormat"),
        opt("orientation"),
        opt("captureTime"),
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query Adobe_images: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(LrImageRow {
                id_local: row.get(0)?,
                root_file: row.get(1)?,
                id_global: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                master_image: row.get(3)?,
                copy_name: row.get(4)?,
                rating: row.get(5)?,
                pick: row.get(6)?,
                color_labels: row.get(7)?,
                file_format: row.get(8)?,
                orientation: row.get(9)?,
                capture_time: row.get(10)?,
            })
        })
        .map_err(|e| CatalogError::Io(format!("read Adobe_images: {e}")))?;
    for r in rows {
        let img = r.map_err(|e| CatalogError::Io(format!("row Adobe_images: {e}")))?;
        map.insert(img.id_local, img);
    }
    Ok(map)
}

fn load_develop_snapshots(conn: &Connection) -> Result<BTreeMap<i64, Vec<LrDevelopSnapshot>>> {
    let mut map: BTreeMap<i64, Vec<LrDevelopSnapshot>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "Adobe_libraryImageDevelopSnapshot") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "Adobe_libraryImageDevelopSnapshot");
    if !cols.contains("image") || !cols.contains("name") {
        return Ok(map);
    }
    let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
    let order_col = if cols.contains("id_local") {
        "id_local"
    } else {
        "rowid"
    };
    let sql = format!(
        "SELECT image, name, {}, {} FROM Adobe_libraryImageDevelopSnapshot ORDER BY {order_col} ASC",
        opt("snapshotID"),
        opt("digest"),
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query Adobe_libraryImageDevelopSnapshot: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| CatalogError::Io(format!("read Adobe_libraryImageDevelopSnapshot: {e}")))?;
    for r in rows {
        let (image, name, snapshot_id, digest) =
            r.map_err(|e| CatalogError::Io(format!("row Adobe_libraryImageDevelopSnapshot: {e}")))?;
        if let (Some(img_id), Some(snap_name)) = (image, name.filter(|n| !n.trim().is_empty())) {
            map.entry(img_id).or_default().push(LrDevelopSnapshot {
                name: snap_name,
                snapshot_id,
                digest,
            });
        }
    }
    Ok(map)
}

fn load_develop_settings(conn: &Connection) -> Result<BTreeMap<i64, String>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "Adobe_imageDevelopSettings") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "Adobe_imageDevelopSettings");
    if !cols.contains("image") || !cols.contains("text") {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare("SELECT image, text FROM Adobe_imageDevelopSettings WHERE text IS NOT NULL")
        .map_err(|e| CatalogError::Io(format!("query Adobe_imageDevelopSettings: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })
        .map_err(|e| CatalogError::Io(format!("read Adobe_imageDevelopSettings: {e}")))?;
    for r in rows {
        let (image, text) =
            r.map_err(|e| CatalogError::Io(format!("row Adobe_imageDevelopSettings: {e}")))?;
        if let (Some(img_id), Some(raw)) = (image, text)
            && !raw.trim().is_empty()
            && raw.len() <= DEFAULT_MAX_XMP_BYTES
        {
            map.insert(img_id, raw);
        }
    }
    Ok(map)
}

fn load_interned_strings(conn: &Connection, table: &str) -> Result<BTreeMap<i64, String>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, table) {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, table);
    if !cols.contains("id_local") || !cols.contains("value") {
        return Ok(map);
    }
    let sql = format!("SELECT id_local, value FROM \"{table}\"");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query {table}: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| CatalogError::Io(format!("read {table}: {e}")))?;
    for r in rows {
        let (id, val) = r.map_err(|e| CatalogError::Io(format!("row {table}: {e}")))?;
        if let Some(v) = val
            && !v.trim().is_empty()
        {
            map.insert(id, v);
        }
    }
    Ok(map)
}

fn load_exif_map(conn: &Connection) -> Result<BTreeMap<i64, LrExifMeta>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgHarvestedExifMetadata") {
        return Ok(map);
    }
    let makes = load_interned_strings(conn, "AgInternedExifCameraMake")?;
    let models = load_interned_strings(conn, "AgInternedExifCameraModel")?;
    let lenses = load_interned_strings(conn, "AgInternedExifLens")?;

    let cols = sqlite_table_columns(conn, "AgHarvestedExifMetadata");
    let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
    let sql = format!(
        "SELECT image, {}, {}, {}, {}, {} FROM AgHarvestedExifMetadata",
        opt("cameraMakeRef"),
        opt("cameraModelRef"),
        opt("lensRef"),
        opt("gpsLatitude"),
        opt("gpsLongitude"),
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query AgHarvestedExifMetadata: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            let image: Option<i64> = row.get(0)?;
            let make_ref: Option<i64> = row.get(1)?;
            let model_ref: Option<i64> = row.get(2)?;
            let lens_ref: Option<i64> = row.get(3)?;
            let lat: Option<f64> = row.get(4)?;
            let lon: Option<f64> = row.get(5)?;
            Ok((image, make_ref, model_ref, lens_ref, lat, lon))
        })
        .map_err(|e| CatalogError::Io(format!("read AgHarvestedExifMetadata: {e}")))?;

    for r in rows {
        let (image, make_ref, model_ref, lens_ref, lat, lon) =
            r.map_err(|e| CatalogError::Io(format!("row AgHarvestedExifMetadata: {e}")))?;
        let Some(img_id) = image else {
            continue;
        };
        let gps = match (lat, lon) {
            (Some(latitude), Some(longitude)) => {
                let g = GpsCoords {
                    latitude,
                    longitude,
                    altitude_m: None,
                };
                if g.validate().is_ok() { Some(g) } else { None }
            }
            _ => None,
        };
        map.insert(
            img_id,
            LrExifMeta {
                camera_make: make_ref.and_then(|id| makes.get(&id).cloned()),
                camera_model: model_ref.and_then(|id| models.get(&id).cloned()),
                lens: lens_ref.and_then(|id| lenses.get(&id).cloned()),
                gps,
            },
        );
    }
    Ok(map)
}

fn load_lr_faces(
    conn: &Connection,
    keywords: &BTreeMap<i64, LrKeyword>,
) -> Result<BTreeMap<i64, Vec<FaceRegion>>> {
    let mut map: BTreeMap<i64, Vec<FaceRegion>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgLibraryFace") {
        return Ok(map);
    }
    let fcols = sqlite_table_columns(conn, "AgLibraryFace");
    for req in ["id_local", "image", "tl_x", "tl_y", "br_x", "br_y"] {
        if !fcols.contains(req) {
            return Ok(map);
        }
    }
    let mut face_tags: BTreeMap<i64, (i64, bool)> = BTreeMap::new();
    if sqlite_table_exists(conn, "AgLibraryKeywordFace") {
        let kfcols = sqlite_table_columns(conn, "AgLibraryKeywordFace");
        if kfcols.contains("face") && kfcols.contains("tag") {
            let sel_rej = if kfcols.contains("userReject") {
                "COALESCE(userReject, 0)"
            } else {
                "0"
            };
            let sel_pick = if kfcols.contains("userPick") {
                "COALESCE(userPick, 1)"
            } else {
                "1"
            };
            let order_clause = if kfcols.contains("id_local") {
                " ORDER BY id_local ASC"
            } else {
                ""
            };
            let sql = format!(
                "SELECT face, tag, {sel_rej}, {sel_pick} FROM AgLibraryKeywordFace{order_clause}"
            );
            if let Ok(mut stmt) = conn.prepare(&sql)
                && let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(3)?.unwrap_or(1),
                    ))
                })
            {
                for (f_opt, t_opt, rej, pick) in rows.flatten() {
                    if rej != 0 {
                        continue;
                    }
                    if let (Some(fid), Some(tid)) = (f_opt, t_opt) {
                        let is_pick = pick != 0;
                        match face_tags.get_mut(&fid) {
                            Some(entry) if !entry.1 && is_pick => *entry = (tid, true),
                            Some(_) => {}
                            None => {
                                face_tags.insert(fid, (tid, is_pick));
                            }
                        }
                    }
                }
            }
        }
    }

    let sel_region_type = if fcols.contains("regionType") {
        "regionType"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT id_local, image, tl_x, tl_y, br_x, br_y, {sel_region_type} FROM AgLibraryFace ORDER BY id_local ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query AgLibraryFace: {e}")))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<f64>>(2)?,
                r.get::<_, Option<f64>>(3)?,
                r.get::<_, Option<f64>>(4)?,
                r.get::<_, Option<f64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;

    for row in rows {
        let (face_id, img_opt, tl_x_opt, tl_y_opt, br_x_opt, br_y_opt, rtype_opt) =
            row.map_err(|e| CatalogError::Io(e.to_string()))?;
        let (Some(img_id), Some(tl_x), Some(tl_y), Some(br_x), Some(br_y)) =
            (img_opt, tl_x_opt, tl_y_opt, br_x_opt, br_y_opt)
        else {
            continue;
        };
        let w = br_x - tl_x;
        let h = br_y - tl_y;
        let Ok(rect) = RegionRect::new(tl_x as f32, tl_y as f32, w as f32, h as f32) else {
            continue;
        };
        let kind = match rtype_opt.unwrap_or(0) {
            2 => RegionKind::Pet,
            _ => RegionKind::Face,
        };
        let (subject, display_name, provenance) = match face_tags.get(&face_id) {
            Some(&(tag_id, true)) => {
                if let Some(kw) = keywords.get(&tag_id) {
                    let name = kw.name.trim().to_owned();
                    if name.is_empty() {
                        (
                            RegionSubject::Unassigned,
                            None,
                            TagProvenance::Auto {
                                model: "lightroom-face".to_owned(),
                                model_version: "v1".to_owned(),
                                confidence: 1.0,
                            },
                        )
                    } else {
                        (
                            RegionSubject::Named(PersonId::from_seed(&name)),
                            Some(name),
                            TagProvenance::Human {
                                actor_id: crate::model::ActorId::parse("lightroom")?,
                            },
                        )
                    }
                } else {
                    (
                        RegionSubject::Unassigned,
                        None,
                        TagProvenance::Auto {
                            model: "lightroom-face".to_owned(),
                            model_version: "v1".to_owned(),
                            confidence: 1.0,
                        },
                    )
                }
            }
            Some(&(_, false)) | None => (
                RegionSubject::Unassigned,
                None,
                TagProvenance::Auto {
                    model: "lightroom-face".to_owned(),
                    model_version: "v1".to_owned(),
                    confidence: 1.0,
                },
            ),
        };
        map.entry(img_id).or_default().push(FaceRegion {
            id: RegionId::parse(&format!("lr_face_{face_id}"))?,
            rect,
            kind,
            subject,
            display_name,
            provenance,
            detector_landmarks: None,
        });
    }
    Ok(map)
}

#[derive(Debug, Clone, Default)]
struct LrIptcMeta {
    caption: Option<String>,
    copyright: Option<String>,
}

fn load_iptc_map(conn: &Connection) -> Result<BTreeMap<i64, LrIptcMeta>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgLibraryIPTC") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "AgLibraryIPTC");
    if !cols.contains("image") {
        return Ok(map);
    }
    let sel_cap = if cols.contains("caption") {
        "caption"
    } else {
        "NULL"
    };
    let sel_copy = if cols.contains("copyright") {
        "copyright"
    } else {
        "NULL"
    };
    let sql = format!("SELECT image, {sel_cap}, {sel_copy} FROM AgLibraryIPTC");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query AgLibraryIPTC: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| CatalogError::Io(format!("read AgLibraryIPTC: {e}")))?;
    for r in rows {
        let (img_opt, cap_opt, copy_opt) =
            r.map_err(|e| CatalogError::Io(format!("row AgLibraryIPTC: {e}")))?;
        let Some(img_id) = img_opt else {
            continue;
        };
        let caption = cap_opt
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let copyright = copy_opt
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if caption.is_some() || copyright.is_some() {
            map.insert(img_id, LrIptcMeta { caption, copyright });
        }
    }
    Ok(map)
}

fn load_additional_xmp(conn: &Connection) -> Result<BTreeMap<i64, String>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "Adobe_AdditionalMetadata") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "Adobe_AdditionalMetadata");
    if !cols.contains("image") || !cols.contains("xmp") {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare("SELECT image, xmp FROM Adobe_AdditionalMetadata WHERE xmp IS NOT NULL")
        .map_err(|e| CatalogError::Io(format!("query Adobe_AdditionalMetadata: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| CatalogError::Io(format!("read Adobe_AdditionalMetadata: {e}")))?;
    for r in rows {
        let (img_id, xml) =
            r.map_err(|e| CatalogError::Io(format!("row Adobe_AdditionalMetadata: {e}")))?;
        if !xml.trim().is_empty() && xml.len() <= DEFAULT_MAX_XMP_BYTES {
            map.insert(img_id, xml);
        }
    }
    Ok(map)
}

#[derive(Debug, Clone)]
struct LrKeyword {
    name: String,
    parent: Option<i64>,
}

fn load_keywords(conn: &Connection) -> Result<BTreeMap<i64, LrKeyword>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgLibraryKeyword") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "AgLibraryKeyword");
    let sql = format!(
        "SELECT id_local, name, {} FROM AgLibraryKeyword",
        if cols.contains("parent") {
            "parent"
        } else {
            "NULL"
        }
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query AgLibraryKeyword: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
        .map_err(|e| CatalogError::Io(format!("read AgLibraryKeyword: {e}")))?;
    for r in rows {
        let (id, name, parent) =
            r.map_err(|e| CatalogError::Io(format!("row AgLibraryKeyword: {e}")))?;
        if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
            map.insert(id, LrKeyword { name, parent });
        }
    }
    Ok(map)
}

fn resolve_keyword_path(id: i64, keywords: &BTreeMap<i64, LrKeyword>) -> Result<Option<TagPath>> {
    let mut parts = Vec::new();
    let mut cur = Some(id);
    let mut seen = BTreeSet::new();
    while let Some(cid) = cur {
        if !seen.insert(cid) {
            break;
        }
        let Some(kw) = keywords.get(&cid) else {
            break;
        };
        parts.push(kw.name.trim());
        cur = kw.parent;
    }
    if parts.is_empty() {
        return Ok(None);
    }
    parts.reverse();
    Ok(Some(TagPath::parse(&parts.join("|"))?))
}

fn load_image_keywords(conn: &Connection) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut map: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgLibraryKeywordImage") {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare("SELECT image, tag FROM AgLibraryKeywordImage")
        .map_err(|e| CatalogError::Io(format!("query AgLibraryKeywordImage: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| CatalogError::Io(format!("read AgLibraryKeywordImage: {e}")))?;
    for r in rows {
        let (image, tag) =
            r.map_err(|e| CatalogError::Io(format!("row AgLibraryKeywordImage: {e}")))?;
        map.entry(image).or_default().push(tag);
    }
    Ok(map)
}

fn load_stacks(conn: &Connection) -> Result<BTreeMap<i64, i64>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "AgLibraryFolderStackImage") {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare("SELECT image, stack FROM AgLibraryFolderStackImage")
        .map_err(|e| CatalogError::Io(format!("query AgLibraryFolderStackImage: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| CatalogError::Io(format!("read AgLibraryFolderStackImage: {e}")))?;
    for r in rows {
        let (image, stack) =
            r.map_err(|e| CatalogError::Io(format!("row AgLibraryFolderStackImage: {e}")))?;
        map.insert(image, stack);
    }
    Ok(map)
}

struct LrColFamily<'a> {
    col_table: &'a str,
    content_table: &'a str,
    image_table: &'a str,
    id_prefix: &'a str,
}

fn import_lr_collections(
    conn: &Connection,
    image_id_to_ref: &BTreeMap<i64, VariantRef>,
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    report: &mut ConversionReport,
) -> Result<()> {
    import_lr_collection_family(
        conn,
        LrColFamily {
            col_table: "AgLibraryCollection",
            content_table: "AgLibraryCollectionContent",
            image_table: "AgLibraryCollectionImage",
            id_prefix: "lr-col",
        },
        image_id_to_ref,
        state,
        clock,
        now_ms,
        report,
    )?;
    import_lr_collection_family(
        conn,
        LrColFamily {
            col_table: "AgLibraryPublishedCollection",
            content_table: "AgLibraryPublishedCollectionContent",
            image_table: "AgLibraryPublishedCollectionImage",
            id_prefix: "lr-pubcol",
        },
        image_id_to_ref,
        state,
        clock,
        now_ms,
        report,
    )?;
    Ok(())
}

fn import_lr_collection_family(
    conn: &Connection,
    fam: LrColFamily<'_>,
    image_id_to_ref: &BTreeMap<i64, VariantRef>,
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    report: &mut ConversionReport,
) -> Result<()> {
    let LrColFamily {
        col_table,
        content_table,
        image_table,
        id_prefix,
    } = fam;
    if !sqlite_table_exists(conn, col_table) {
        return Ok(());
    }
    let cols = sqlite_table_columns(conn, col_table);
    let sql = format!(
        "SELECT id_local, name, {}, {}, {} FROM \"{col_table}\" ORDER BY id_local ASC",
        if cols.contains("creationId") {
            "creationId"
        } else {
            "''"
        },
        if cols.contains("parent") {
            "parent"
        } else {
            "NULL"
        },
        if cols.contains("systemOnly") {
            "systemOnly"
        } else {
            "0"
        },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query {col_table}: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })
        .map_err(|e| CatalogError::Io(format!("read {col_table}: {e}")))?;

    let mut content_map: BTreeMap<i64, String> = BTreeMap::new();
    if sqlite_table_exists(conn, content_table) {
        let csql = format!(
            "SELECT collection, content FROM \"{content_table}\" WHERE content IS NOT NULL"
        );
        let mut cstmt = conn
            .prepare(&csql)
            .map_err(|e| CatalogError::Io(format!("query {content_table}: {e}")))?;
        let crows = cstmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| CatalogError::Io(format!("read {content_table}: {e}")))?;
        for r in crows {
            let (cid, content) =
                r.map_err(|e| CatalogError::Io(format!("row {content_table}: {e}")))?;
            content_map.insert(cid, content);
        }
    }

    let mut parsed_cols = Vec::new();
    for r in rows {
        let (id_local, name, creation_id, parent, system_only) =
            r.map_err(|e| CatalogError::Io(format!("row {col_table}: {e}")))?;
        if system_only.unwrap_or(0) != 0 {
            continue;
        }
        let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
            continue;
        };
        parsed_cols.push((id_local, name, creation_id.unwrap_or_default(), parent));
    }

    let valid_ids: BTreeSet<i64> = parsed_cols.iter().map(|(id, _, _, _)| *id).collect();
    for (idx, (id_local, name, creation_id, parent)) in parsed_cols.into_iter().enumerate() {
        let cid = CollectionId::parse(&format!("{id_prefix}-{id_local}"))?;
        let parent_id = parent
            .filter(|p| valid_ids.contains(p))
            .map(|p| CollectionId::parse(&format!("{id_prefix}-{p}")))
            .transpose()?;

        let is_set = creation_id.contains("group") || creation_id.contains("published_group");
        let is_smart =
            creation_id.contains("smart_collection") || creation_id.contains("smart_published");
        let (role, smart_query) = if is_set {
            (CollectionRole::Set, None)
        } else if is_smart {
            let raw_content = content_map.get(&id_local).map(String::as_str).unwrap_or("");
            match parse_lr_smart_predicate(raw_content) {
                Some(pred) => (CollectionRole::SmartAlbum, Some(pred)),
                None => {
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: content_table.to_owned(),
                        asset_id: None,
                        path: Some(name.clone()),
                        message: "unrecognized Lightroom smart collection query; imported with fail-closed empty SmartAlbum predicate (raw query omitted)".to_owned(),
                    });
                    (CollectionRole::SmartAlbum, Some(SmartPredicate::Or(vec![])))
                }
            }
        } else {
            (CollectionRole::Album, None)
        };

        let ev = make_event(
            clock,
            now_ms,
            CatalogOp::UpsertCollection {
                id: cid.clone(),
                name,
                parent_id,
                role,
                sort_order: idx as i64,
                smart_query,
            },
        )?;
        state.apply_event(&ev)?;
        report.collections_processed += 1;
    }

    if sqlite_table_exists(conn, image_table) {
        let cols = sqlite_table_columns(conn, image_table);
        let sql = format!(
            "SELECT collection, image, {} FROM \"{image_table}\" ORDER BY id_local ASC",
            if cols.contains("positionInCollection") {
                "positionInCollection"
            } else {
                "NULL"
            }
        );
        let mut istmt = conn
            .prepare(&sql)
            .map_err(|e| CatalogError::Io(format!("query {image_table}: {e}")))?;
        let irows = istmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                ))
            })
            .map_err(|e| CatalogError::Io(format!("read {image_table}: {e}")))?;
        for (idx, r) in irows.enumerate() {
            let (col_local, img_local, pos) =
                r.map_err(|e| CatalogError::Io(format!("row {image_table}: {e}")))?;
            if !valid_ids.contains(&col_local) {
                continue;
            }
            let Some(vref) = image_id_to_ref.get(&img_local) else {
                continue;
            };
            let order_key = pos.filter(|v| v.is_finite()).unwrap_or(idx as f64);
            let ev = make_event(
                clock,
                now_ms,
                CatalogOp::AddCollectionItem {
                    collection_id: CollectionId::parse(&format!("{id_prefix}-{col_local}"))?,
                    item: vref.clone(),
                    order_key,
                },
            )?;
            state.apply_event(&ev)?;
        }
    }

    Ok(())
}

fn extract_lua_field_impl(block: &str, key: &str, required_depth: Option<usize>) -> Option<String> {
    let bytes = block.as_bytes();
    let mut depth = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    let mut idx = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            idx += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            idx += 1;
            continue;
        }
        if b == b'{' {
            depth += 1;
            idx += 1;
            continue;
        }
        if b == b'}' {
            depth = depth.saturating_sub(1);
            idx += 1;
            continue;
        }
        if required_depth.is_none_or(|req| depth == req) && bytes[idx..].starts_with(key.as_bytes())
        {
            let boundary_ok =
                idx == 0 || (!bytes[idx - 1].is_ascii_alphanumeric() && bytes[idx - 1] != b'_');
            let after_key = idx + key.len();
            let right_ok = after_key >= bytes.len()
                || (!bytes[after_key].is_ascii_alphanumeric() && bytes[after_key] != b'_');
            if boundary_ok && right_ok {
                let rest = block[after_key..].trim_start();
                if let Some(rest) = rest.strip_prefix('=') {
                    let rest = rest.trim_start();
                    if let Some(q) = rest.strip_prefix('"') {
                        let mut out = String::new();
                        let mut esc = false;
                        for ch in q.chars() {
                            if esc {
                                out.push(ch);
                                esc = false;
                            } else if ch == '\\' {
                                esc = true;
                            } else if ch == '"' {
                                return Some(out);
                            } else {
                                out.push(ch);
                            }
                        }
                        return None;
                    } else if let Some(q) = rest.strip_prefix('\'') {
                        let mut out = String::new();
                        let mut esc = false;
                        for ch in q.chars() {
                            if esc {
                                out.push(ch);
                                esc = false;
                            } else if ch == '\\' {
                                esc = true;
                            } else if ch == '\'' {
                                return Some(out);
                            } else {
                                out.push(ch);
                            }
                        }
                        return None;
                    }
                    let token: String = rest
                        .chars()
                        .take_while(|c| {
                            c.is_ascii_alphanumeric()
                                || matches!(c, '+' | '-' | '_' | '.' | '>' | '<' | '=')
                        })
                        .collect();
                    if !token.is_empty() {
                        return Some(token);
                    }
                }
            }
        }
        idx += 1;
    }
    None
}

fn extract_lua_field(block: &str, key: &str) -> Option<String> {
    extract_lua_field_impl(block, key, None)
}

fn extract_lua_field_at_depth(block: &str, key: &str, depth: usize) -> Option<String> {
    extract_lua_field_impl(block, key, Some(depth))
}

fn extract_lua_brace_blocks(raw: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut depth = 0usize;
    let mut start_idx: Option<usize> = None;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            continue;
        }
        if ch == '{' {
            depth += 1;
            if depth == 2 {
                start_idx = Some(idx);
            }
        } else if ch == '}' {
            if depth == 2
                && let Some(st) = start_idx.take()
            {
                let inner = &raw[st..=idx];
                if inner.contains("criteria") && !inner[1..inner.len() - 1].contains('{') {
                    blocks.push(inner.to_owned());
                }
            }
            depth = depth.saturating_sub(1);
        }
    }
    blocks
}

fn normalize_lr_smart_color(raw: &str) -> Option<ColorLabel> {
    let lower = raw.trim().to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "red" => "Red",
        "yellow" => "Yellow",
        "green" => "Green",
        "blue" => "Blue",
        "purple" => "Purple",
        "orange" => "Orange",
        "pink" => "Pink",
        _ => raw.trim(),
    };
    ColorLabel::parse(mapped).ok()
}

fn parse_single_lr_criterion(block: &str) -> Option<SmartPredicate> {
    let criteria = extract_lua_field(block, "criteria")?;
    let operation = extract_lua_field(block, "operation")?;
    let value = extract_lua_field(block, "value")?;
    match (criteria.as_str(), operation.as_str(), value.as_str()) {
        ("rating", ">=", v) => {
            let r = v.parse::<i8>().ok()?;
            Rating::new(r).ok().map(SmartPredicate::RatingGte)
        }
        ("rating", "==", v) => {
            let r = v.parse::<i8>().ok()?;
            Rating::new(r).ok().map(SmartPredicate::RatingEq)
        }
        ("rating", ">", v) => {
            let r = v.parse::<i8>().ok()?;
            Rating::new(r.saturating_add(1))
                .ok()
                .map(SmartPredicate::RatingGte)
        }
        ("rating", "<=", v) => {
            let r = v.parse::<i8>().ok()?;
            let next = r.saturating_add(1);
            Rating::new(next)
                .ok()
                .map(|rat| SmartPredicate::Not(Box::new(SmartPredicate::RatingGte(rat))))
        }
        ("rating", "<", v) => {
            let r = v.parse::<i8>().ok()?;
            Rating::new(r)
                .ok()
                .map(|rat| SmartPredicate::Not(Box::new(SmartPredicate::RatingGte(rat))))
        }
        ("pick", "==", "1" | "pick") => Some(SmartPredicate::FlagIs(Flag::Pick)),
        ("pick", "==", "-1" | "reject") => Some(SmartPredicate::FlagIs(Flag::Reject)),
        ("pick", "==", "0" | "unflagged" | "none") => Some(SmartPredicate::FlagIs(Flag::None)),
        ("pick", "!=", "1" | "pick") => Some(SmartPredicate::Not(Box::new(
            SmartPredicate::FlagIs(Flag::Pick),
        ))),
        ("pick", "!=", "-1" | "reject") => Some(SmartPredicate::Not(Box::new(
            SmartPredicate::FlagIs(Flag::Reject),
        ))),
        ("labelColor" | "colorLabel" | "label", "==", v) => {
            normalize_lr_smart_color(v).map(SmartPredicate::ColorLabelIs)
        }
        ("labelColor" | "colorLabel" | "label", "!=", v) => normalize_lr_smart_color(v)
            .map(|c| SmartPredicate::Not(Box::new(SmartPredicate::ColorLabelIs(c)))),
        ("keywords" | "keyword", "any" | "words" | "all" | "==", v) => {
            let trimmed = v.trim();
            if !trimmed.contains(char::is_whitespace)
                && let Ok(tp) = TagPath::parse(trimmed)
            {
                Some(SmartPredicate::HasTag(tp))
            } else {
                None
            }
        }
        ("camera" | "cameraModel" | "cameraMake", "any" | "contains" | "==" | "words", v) => {
            let t = v.trim();
            (!t.is_empty()).then(|| SmartPredicate::CameraContains(t.to_owned()))
        }
        ("all" | "anyText" | "caption" | "title" | "filename", "any" | "contains" | "words", v) => {
            let t = v.trim();
            (!t.is_empty()).then(|| SmartPredicate::TextQuery(t.to_owned()))
        }
        _ => None,
    }
}

fn parse_lr_smart_predicate(raw: &str) -> Option<SmartPredicate> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(pred) = serde_json::from_str::<SmartPredicate>(trimmed)
        && pred.validate().is_ok()
    {
        return Some(pred);
    }
    let combine = extract_lua_field_at_depth(trimmed, "combine", 1).or_else(|| {
        (!trimmed.contains('{'))
            .then(|| extract_lua_field(trimmed, "combine"))
            .flatten()
    });
    if !matches!(
        combine.as_deref(),
        None | Some("intersect" | "union" | "all" | "any" | "exclude" | "none")
    ) {
        return None;
    }

    let blocks = extract_lua_brace_blocks(trimmed);
    let total_criteria = trimmed.matches("criteria").count();
    if blocks.is_empty() || blocks.len() != total_criteria {
        return None;
    }

    let mut preds = Vec::with_capacity(blocks.len());
    for blk in blocks {
        preds.push(parse_single_lr_criterion(&blk)?);
    }
    let combined = if preds.len() == 1 {
        let single = preds.into_iter().next()?;
        if matches!(combine.as_deref(), Some("exclude" | "none")) {
            SmartPredicate::Not(Box::new(single))
        } else {
            single
        }
    } else {
        match combine.as_deref() {
            None | Some("intersect" | "all") => SmartPredicate::And(preds),
            Some("union" | "any") => SmartPredicate::Or(preds),
            Some("exclude" | "none") => SmartPredicate::Not(Box::new(SmartPredicate::Or(preds))),
            _ => return None,
        }
    };
    combined.validate().ok()?;
    Some(combined)
}

fn populate_edit_delta_from_lookup(
    get_num: impl Fn(&str) -> Option<f64>,
    delta: &mut EditDelta,
) -> bool {
    let mut any = false;
    if let Some(v) = get_num("Exposure2012").or_else(|| get_num("Exposure")) {
        delta.ev_delta = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Temperature") {
        delta.wb_temp_k = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Tint") {
        delta.wb_tint = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Contrast2012").or_else(|| get_num("Contrast")) {
        delta.contrast = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Highlights2012") {
        delta.highlights = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Shadows2012") {
        delta.shadows = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Whites2012") {
        delta.whites = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Blacks2012") {
        delta.blacks = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Clarity2012") {
        delta.clarity = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Vibrance") {
        delta.vibrance = Some(v);
        any = true;
    }
    if let Some(v) = get_num("Saturation") {
        delta.saturation = Some(v);
        any = true;
    }
    if let (Some(top), Some(left), Some(bottom), Some(right)) = (
        get_num("CropTop"),
        get_num("CropLeft"),
        get_num("CropBottom"),
        get_num("CropRight"),
    ) {
        let angle_deg = get_num("CropAngle").unwrap_or(0.0);
        let rect = CropRect {
            top,
            left,
            bottom,
            right,
            angle_deg,
        };
        if rect.validate().is_ok() {
            delta.crop = Some(rect);
            if angle_deg != 0.0 {
                delta.rotation_deg = Some(angle_deg);
            }
            any = true;
        }
    } else if let Some(angle) = get_num("CropAngle") {
        delta.rotation_deg = Some(angle);
        any = true;
    }
    any
}

fn parse_lr_lua_develop_settings(raw: &str) -> Result<Option<EditDelta>> {
    let mut delta = EditDelta::default();
    let top_depth =
        usize::from(raw.trim_start().starts_with("s") || raw.trim_start().starts_with('{'));
    let get_num = |key: &str| -> Option<f64> {
        let raw_val = if top_depth == 1 && raw.contains('{') {
            extract_lua_field_at_depth(raw, key, 1)
        } else {
            extract_lua_field(raw, key)
        };
        raw_val
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite())
    };
    if populate_edit_delta_from_lookup(get_num, &mut delta) {
        delta.validate()?;
        Ok(Some(delta))
    } else {
        Ok(None)
    }
}

fn parse_lr_orientation(raw: &str) -> Option<Orientation> {
    match raw.trim() {
        "AB" | "1" => Orientation::new(1).ok(),
        "BA" | "2" => Orientation::new(2).ok(),
        "CD" | "3" => Orientation::new(3).ok(),
        "DC" | "4" => Orientation::new(4).ok(),
        "AD" | "5" => Orientation::new(5).ok(),
        "BC" | "6" => Orientation::new(6).ok(),
        "CB" | "7" => Orientation::new(7).ok(),
        "DA" | "8" => Orientation::new(8).ok(),
        _ => None,
    }
}

fn orientation_to_lr(ori: Orientation) -> &'static str {
    match ori.as_u8() {
        1 => "AB",
        2 => "BA",
        3 => "CD",
        4 => "DC",
        5 => "AD",
        6 => "BC",
        7 => "CB",
        8 => "DA",
        _ => "AB",
    }
}

fn parse_crs_from_sidecar(sidecar: &XmpSidecar) -> Result<Option<EditDelta>> {
    let mut delta = EditDelta::default();
    let get_f64 = |name: &str| -> Option<f64> {
        sidecar
            .foreign_attribute(NS_CRS, name)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
    };
    let mut any = populate_edit_delta_from_lookup(get_f64, &mut delta);

    // Extract `crs:ToneCurvePV2012` points (exact element only; ignore Red/Green/Blue channel curves).
    for child in &sidecar.foreign_children {
        if child.contains("ToneCurvePV2012") {
            let wrapped = format!(
                "<r xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:crs=\"{NS_CRS}\">{child}</r>"
            );
            if let Ok(doc) = roxmltree::Document::parse(&wrapped) {
                for curve_node in doc.descendants().filter(|n| {
                    n.is_element()
                        && n.tag_name().name() == "ToneCurvePV2012"
                        && n.tag_name().namespace() == Some(NS_CRS)
                }) {
                    let mut pts = Vec::new();
                    for li in curve_node
                        .descendants()
                        .filter(|n| n.is_element() && n.tag_name().name() == "li")
                    {
                        if let Some(txt) = li.text()
                            && let Some((xs, ys)) = txt.split_once(',')
                            && let (Ok(x), Ok(y)) =
                                (xs.trim().parse::<f64>(), ys.trim().parse::<f64>())
                            && x.is_finite()
                            && y.is_finite()
                        {
                            pts.push(CurvePoint { x, y });
                        }
                    }
                    if !pts.is_empty() {
                        delta.tone_curve = pts;
                        any = true;
                    }
                }
            }
        }
    }

    if any {
        delta.validate()?;
        Ok(Some(delta))
    } else {
        Ok(None)
    }
}

fn extract_crs_passthrough(sidecar: &XmpSidecar) -> Result<String> {
    let mut env = XmpForeignEnvelope::default();
    if let Some(uri) = sidecar.namespaces.get("crs") {
        env.namespaces.insert("crs".to_owned(), uri.clone());
    }
    for attr in &sidecar.foreign_attrs {
        if attr.namespace.as_deref() == Some(NS_CRS) {
            env.foreign_attrs.push(attr.clone());
        }
    }
    for child in &sidecar.foreign_children {
        if child.contains("crs:") || child.contains(NS_CRS) {
            env.foreign_children.push(child.clone());
        }
    }
    for desc in &sidecar.foreign_descriptions {
        if desc.contains("crs:") || desc.contains(NS_CRS) {
            env.foreign_descriptions.push(desc.clone());
        }
    }
    if env.is_empty() {
        Ok(String::new())
    } else {
        Ok(serde_json::to_string(&env)?)
    }
}

fn apply_crs_for_xmp_file(
    xp: &Path,
    base_dir: &Path,
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let xml = crate::error::read_limited_string(xp, "XMP", DEFAULT_MAX_XMP_BYTES)?;
    let sidecar = XmpSidecar::parse(&xml)?;
    let rel_os = xp
        .strip_prefix(base_dir)
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    let rel = sanitize_rel_path(&rel_os.to_string_lossy())?;
    let probe = probe_xmp_paired_media(xp, &rel, &sidecar)?;
    let asset_id = probe
        .asset_id
        .or(sidecar.asset_id)
        .unwrap_or_else(|| offline_surrogate_id("xmp", rel.as_str()));
    if !state.assets.contains_key(&AssetKey(asset_id)) {
        return Ok(());
    }
    let crs_pass = extract_crs_passthrough(&sidecar)?;
    let parsed_crs = if opts.policy.parametric_edits
        == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough
    {
        parse_crs_from_sidecar(&sidecar)?
    } else {
        None
    };
    if parsed_crs.is_some() || !crs_pass.is_empty() {
        let mut variant = state
            .get_asset(asset_id)
            .and_then(|a| a.variants.get(&VariantId::master()).cloned())
            .unwrap_or_else(Variant::master);
        if let Some(ref crs) = parsed_crs {
            merge_edit_delta_if_unset_common(&mut variant.edit_delta, crs);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "crs:*".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel.to_string()),
                message: "mapped Lightroom crs: attributes to approximate EditDelta".to_owned(),
            });
        }
        if !crs_pass.is_empty() {
            variant
                .foreign_passthrough
                .insert("crs".to_owned(), crs_pass);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "crs:passthrough".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel.to_string()),
                message: "preserved Lightroom crs: attributes verbatim".to_owned(),
            });
        }
        let ev = make_event(
            clock,
            now_ms,
            CatalogOp::UpsertVariant {
                asset_id,
                variant,
                base_revs: Vec::new(),
            },
        )?;
        state.apply_event(&ev)?;
    }
    Ok(())
}

fn parse_crs_into_state_from_xmp_file(
    xp: &Path,
    state: &mut CatalogState,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let base_dir = xp
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    for wm in state.actor_watermarks.values() {
        clock.receive(now_ms, wm);
    }
    apply_crs_for_xmp_file(xp, base_dir, state, &mut clock, now_ms, opts, report)
}

fn restore_crs_passthrough_onto_sidecar(variant: &Variant, sidecar: &mut XmpSidecar) {
    if let Some(raw_env) = variant.foreign_passthrough.get(PASSTHROUGH_XMP_FOREIGN_KEY)
        && let Ok(env) = serde_json::from_str::<XmpForeignEnvelope>(raw_env)
    {
        env.apply_to_sidecar(sidecar);
        return;
    }
    if let Some(crs_raw) = variant.foreign_passthrough.get("crs") {
        if let Ok(env) = serde_json::from_str::<XmpForeignEnvelope>(crs_raw) {
            env.apply_to_sidecar(sidecar);
            return;
        }
        sidecar
            .namespaces
            .entry("crs".to_owned())
            .or_insert_with(|| NS_CRS.to_owned());
        for line in crs_raw.lines() {
            let trimmed = line.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && !trimmed.starts_with('<')
                && !k.trim().is_empty()
                && k.trim()
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && k.trim()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && sidecar.foreign_attribute(NS_CRS, k.trim()).is_none()
            {
                upsert_foreign_attr(
                    &mut sidecar.foreign_attrs,
                    "crs",
                    NS_CRS,
                    k.trim(),
                    v.trim(),
                );
            }
        }
    }
}

fn apply_crs_to_sidecar_for_variant(
    asset_id: AssetId,
    variant: &Variant,
    sidecar: &mut XmpSidecar,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    restore_crs_passthrough_onto_sidecar(variant, sidecar);
    if opts.policy.parametric_edits == ParametricEditPolicy::PassthroughOnly {
        return Ok(());
    }
    if variant.edit_delta.is_empty() {
        return Ok(());
    }

    sidecar
        .namespaces
        .insert("crs".to_owned(), NS_CRS.to_owned());
    let ed = &variant.edit_delta;
    let mut mapped_any = false;

    let mut set_num = |name: &str, v: Option<f64>| {
        if let Some(val) = v {
            upsert_foreign_attr(
                &mut sidecar.foreign_attrs,
                "crs",
                NS_CRS,
                name,
                format!("{val}"),
            );
            mapped_any = true;
        }
    };
    set_num("Exposure2012", ed.ev_delta);
    set_num("Temperature", ed.wb_temp_k);
    set_num("Tint", ed.wb_tint);
    set_num("Contrast2012", ed.contrast);
    set_num("Highlights2012", ed.highlights);
    set_num("Shadows2012", ed.shadows);
    set_num("Whites2012", ed.whites);
    set_num("Blacks2012", ed.blacks);
    set_num("Clarity2012", ed.clarity);
    set_num("Vibrance", ed.vibrance);
    set_num("Saturation", ed.saturation);

    if let Some(crop) = &ed.crop {
        set_num("CropTop", Some(crop.top));
        set_num("CropLeft", Some(crop.left));
        set_num("CropBottom", Some(crop.bottom));
        set_num("CropRight", Some(crop.right));
        set_num("CropAngle", Some(ed.rotation_deg.unwrap_or(crop.angle_deg)));
        upsert_foreign_attr(&mut sidecar.foreign_attrs, "crs", NS_CRS, "HasCrop", "True");
    } else if let Some(angle) = ed.rotation_deg {
        set_num("CropAngle", Some(angle));
    }

    if mapped_any {
        upsert_foreign_attr(
            &mut sidecar.foreign_attrs,
            "crs",
            NS_CRS,
            "HasSettings",
            "True",
        );
        if sidecar
            .foreign_attribute(NS_CRS, "ProcessVersion")
            .is_none()
        {
            upsert_foreign_attr(
                &mut sidecar.foreign_attrs,
                "crs",
                NS_CRS,
                "ProcessVersion",
                "11.0",
            );
        }
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Approximate,
            field: "crs:*".to_owned(),
            asset_id: Some(asset_id),
            path: None,
            message: "exported EditDelta sliders/crop to approximate Lightroom crs: XMP attributes"
                .to_owned(),
        });
    }
    Ok(())
}

fn apply_crs_to_sidecar(
    asset: &Asset,
    sidecar: &mut XmpSidecar,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let Some(master) = asset
        .variants
        .values()
        .find(|v| v.is_master)
        .or_else(|| asset.variants.values().next())
    else {
        return Ok(());
    };
    apply_crs_to_sidecar_for_variant(asset.id, master, sidecar, opts, report)
}

fn export_lightroom_xmp_dir(
    catalog: &CatalogState,
    dir: Option<&Path>,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<Vec<(RelPath, String)>> {
    export_assets_to_xmp_dir(
        catalog,
        dir,
        opts,
        true,
        |asset, sidecar, rep| apply_crs_to_sidecar(asset, sidecar, opts, rep),
        report,
    )
}

fn export_lrcat_copy(
    catalog: &CatalogState,
    target_lrcat: &Path,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let assets = catalog.active_assets();
    let collections = catalog.active_collections();
    report.assets_processed = assets.len();
    report.collections_processed = collections.len();

    let backup_path = write_sqlite_copy_verified(target_lrcat, opts.dry_run, |conn| {
        conn.execute_batch(
            "CREATE TABLE Adobe_variablesTable (id_local INTEGER PRIMARY KEY, name TEXT, value TEXT);
             CREATE TABLE AgLibraryRootFolder (
                 id_local INTEGER PRIMARY KEY,
                 id_global TEXT UNIQUE NOT NULL,
                 absolutePath TEXT,
                 name TEXT NOT NULL,
                 relativePathFromCatalog TEXT
             );
             CREATE TABLE AgLibraryFolder (
                 id_local INTEGER PRIMARY KEY,
                 id_global TEXT UNIQUE NOT NULL,
                 pathFromRoot TEXT NOT NULL,
                 rootFolder INTEGER NOT NULL
             );
             CREATE TABLE AgLibraryFile (
                 id_local INTEGER PRIMARY KEY,
                 id_global TEXT UNIQUE NOT NULL,
                 baseName TEXT NOT NULL,
                 extension TEXT NOT NULL,
                 folder INTEGER NOT NULL,
                 idx_filename TEXT NOT NULL,
                 originalFilename TEXT NOT NULL
             );
             CREATE TABLE Adobe_images (
                 id_local INTEGER PRIMARY KEY,
                 id_global TEXT UNIQUE NOT NULL,
                 rootFile INTEGER NOT NULL,
                 masterImage INTEGER,
                 copyName TEXT,
                 rating REAL,
                 pick REAL NOT NULL DEFAULT 0,
                 colorLabels TEXT,
                 fileFormat TEXT,
                 orientation TEXT,
                 captureTime TEXT
             );
             CREATE TABLE AgInternedExifCameraMake (id_local INTEGER PRIMARY KEY, value TEXT UNIQUE);
             CREATE TABLE AgInternedExifCameraModel (id_local INTEGER PRIMARY KEY, value TEXT UNIQUE);
             CREATE TABLE AgInternedExifLens (id_local INTEGER PRIMARY KEY, value TEXT UNIQUE);
             CREATE TABLE AgHarvestedExifMetadata (
                 id_local INTEGER PRIMARY KEY,
                 image INTEGER NOT NULL,
                 cameraMakeRef INTEGER,
                 cameraModelRef INTEGER,
                 lensRef INTEGER,
                 gpsLatitude REAL,
                 gpsLongitude REAL
             );
             CREATE TABLE Adobe_AdditionalMetadata (
                 id_local INTEGER PRIMARY KEY,
                 image INTEGER NOT NULL,
                 xmp TEXT
             );
             CREATE TABLE AgLibraryKeyword (
                 id_local INTEGER PRIMARY KEY,
                 id_global TEXT UNIQUE NOT NULL,
                 name TEXT NOT NULL,
                 parent INTEGER,
                 includeOnExport INTEGER NOT NULL DEFAULT 1
             );
             CREATE TABLE AgLibraryKeywordImage (
                 id_local INTEGER PRIMARY KEY,
                 image INTEGER NOT NULL,
                 tag INTEGER NOT NULL
             );
             CREATE TABLE AgLibraryCollection (
                 id_local INTEGER PRIMARY KEY,
                 creationId TEXT NOT NULL,
                 name TEXT NOT NULL,
                 parent INTEGER,
                 systemOnly INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE AgLibraryCollectionImage (
                 id_local INTEGER PRIMARY KEY,
                 collection INTEGER NOT NULL,
                 image INTEGER NOT NULL,
                 positionInCollection REAL
             );
             CREATE TABLE AgLibraryCollectionContent (
                 id_local INTEGER PRIMARY KEY,
                 collection INTEGER NOT NULL,
                 owningModule TEXT,
                 content TEXT
             );",
        )
        .map_err(|e| CatalogError::Io(format!("create .lrcat schema: {e}")))?;

        conn.execute(
            "INSERT INTO Adobe_variablesTable (id_local, name, value) VALUES (1, 'MudroomCatalogId', ?1)",
            params![catalog.catalog_id],
        )
        .map_err(|e| CatalogError::Io(format!("insert variablesTable: {e}")))?;

        let mut root_ids: BTreeMap<String, i64> = BTreeMap::new();
        let mut folder_ids: BTreeMap<(i64, String), i64> = BTreeMap::new();
        let mut next_root_id = 1i64;
        let mut next_folder_id = 1i64;
        let mut next_img_id = 1i64;
        let mut next_kw_id = 1i64;
        let mut next_kwi_id = 1i64;
        let mut kw_ids: BTreeMap<(Option<i64>, String), i64> = BTreeMap::new();
        let mut make_ids: BTreeMap<String, i64> = BTreeMap::new();
        let mut model_ids: BTreeMap<String, i64> = BTreeMap::new();
        let mut lens_ids: BTreeMap<String, i64> = BTreeMap::new();
        let mut vref_to_img_id: BTreeMap<VariantRef, i64> = BTreeMap::new();

        for (file_id, asset) in (1i64..).zip(assets.iter()) {
            let rel = asset_export_rel_path(asset)?;
            let ep_uri = asset
                .locations
                .iter()
                .find(|l| l.present)
                .or_else(|| asset.locations.first())
                .map(|l| l.endpoint_uri.clone());
            let ep_key = ep_uri
                .as_ref()
                .map_or_else(|| "file:///mudroom".to_owned(), EndpointUri::to_string);

            let root_id = if let Some(&id) = root_ids.get(&ep_key) {
                id
            } else {
                let id = next_root_id;
                next_root_id += 1;
                let abs_p = ep_uri
                    .as_ref()
                    .map(file_uri_to_local_string)
                    .unwrap_or_else(|| "/mudroom".to_owned());
                let name = abs_p
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("root");
                conn.execute(
                    "INSERT INTO AgLibraryRootFolder (id_local, id_global, absolutePath, name, relativePathFromCatalog)
                     VALUES (?1, ?2, ?3, ?4, NULL)",
                    params![id, format!("mr-root-{id}"), abs_p, name],
                )
                .map_err(|e| CatalogError::Io(format!("insert root folder: {e}")))?;
                root_ids.insert(ep_key, id);
                id
            };

            let parent_dir = rel.parent_dir();
            let folder_rel = if parent_dir.is_empty() {
                String::new()
            } else {
                format!("{parent_dir}/")
            };
            let folder_id = if let Some(&id) = folder_ids.get(&(root_id, folder_rel.clone())) {
                id
            } else {
                let id = next_folder_id;
                next_folder_id += 1;
                conn.execute(
                    "INSERT INTO AgLibraryFolder (id_local, id_global, pathFromRoot, rootFolder)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, format!("mr-folder-{id}"), folder_rel, root_id],
                )
                .map_err(|e| CatalogError::Io(format!("insert folder: {e}")))?;
                folder_ids.insert((root_id, folder_rel), id);
                id
            };

            let (base_name, ext) = rel.stem_and_ext();
            let file_name = rel.file_name();
            conn.execute(
                "INSERT INTO AgLibraryFile (id_local, id_global, baseName, extension, folder, idx_filename, originalFilename)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    file_id,
                    format!("mr-file-{}", asset.id.to_hex()),
                    base_name,
                    ext,
                    folder_id,
                    file_name,
                    file_name
                ],
            )
            .map_err(|e| CatalogError::Io(format!("insert AgLibraryFile: {e}")))?;

            let pick_val = match asset.metadata.flag {
                Flag::Pick => 1.0f64,
                Flag::Reject => -1.0f64,
                Flag::None => 0.0f64,
            };
            let rating_val = (asset.metadata.rating != Rating::UNRATED)
                .then_some(f64::from(asset.metadata.rating.as_i8()));
            let color_lbl = asset
                .metadata
                .color_label
                .as_ref()
                .map(|l| {
                    normalize_color_label_for_policy(
                        l.as_str(),
                        opts.policy.color_labels,
                        true,
                        report,
                        Some(asset.id),
                        "Adobe_images.colorLabels",
                    )
                })
                .transpose()?
                .flatten()
                .map(|l| l.as_str().to_owned());

            let master_img_id = next_img_id;
            next_img_id += 1;
            let ori_str = asset.metadata.orientation.map(orientation_to_lr);
            conn.execute(
                "INSERT INTO Adobe_images
                 (id_local, id_global, rootFile, masterImage, copyName, rating, pick, colorLabels, fileFormat, orientation, captureTime)
                 VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    master_img_id,
                    format!("mr-img-{}-{master_img_id}", asset.id.short_hex_8()),
                    file_id,
                    rating_val,
                    pick_val,
                    color_lbl,
                    asset.format,
                    ori_str,
                    asset.metadata.capture_time,
                ],
            )
            .map_err(|e| CatalogError::Io(format!("insert master Adobe_images: {e}")))?;

            let master_vid = asset
                .variants
                .values()
                .find(|v| v.is_master)
                .map_or_else(VariantId::master, |v| v.id.clone());
            vref_to_img_id.insert(
                VariantRef {
                    asset_id: asset.id,
                    variant_id: master_vid.clone(),
                },
                master_img_id,
            );

            // EXIF metadata row.
            let make_ref = intern_str(
                conn,
                "AgInternedExifCameraMake",
                &mut make_ids,
                asset.metadata.camera_make.as_deref(),
            )?;
            let model_ref = intern_str(
                conn,
                "AgInternedExifCameraModel",
                &mut model_ids,
                asset.metadata.camera_model.as_deref(),
            )?;
            let lens_ref = intern_str(
                conn,
                "AgInternedExifLens",
                &mut lens_ids,
                asset.metadata.lens.as_deref(),
            )?;
            conn.execute(
                "INSERT INTO AgHarvestedExifMetadata (id_local, image, cameraMakeRef, cameraModelRef, lensRef, gpsLatitude, gpsLongitude)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    file_id,
                    master_img_id,
                    make_ref,
                    model_ref,
                    lens_ref,
                    asset.metadata.gps.map(|g| g.latitude),
                    asset.metadata.gps.map(|g| g.longitude),
                ],
            )
            .map_err(|e| CatalogError::Io(format!("insert AgHarvestedExifMetadata: {e}")))?;

            // Sidecar XMP snapshot stored in `Adobe_AdditionalMetadata` for master (never duplicating VCs).
            let mut sidecar = XmpSidecar::from_asset(asset);
            sidecar.variants.retain(|v| v.id == master_vid);
            if opts.policy.virtual_copies == VirtualCopyPolicy::FlattenMasterOnly
                && asset.variants.len() > 1
            {
                let omitted = asset.variants.len() - 1;
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Approximate,
                    field: "mudroom:Variant".to_owned(),
                    asset_id: Some(asset.id),
                    path: Some(rel.to_string()),
                    message: format!(
                        "flattened {omitted} non-master virtual copy variant(s) per VirtualCopyPolicy::FlattenMasterOnly"
                    ),
                });
            }
            apply_crs_to_sidecar(asset, &mut sidecar, opts, report)?;
            let xml = sidecar.to_xml_string()?;
            conn.execute(
                "INSERT INTO Adobe_AdditionalMetadata (id_local, image, xmp) VALUES (?1, ?2, ?3)",
                params![master_img_id, master_img_id, xml],
            )
            .map_err(|e| CatalogError::Io(format!("insert Adobe_AdditionalMetadata: {e}")))?;

            // Hierarchical keywords.
            for tag in &asset.metadata.tags {
                let mut parent_kw: Option<i64> = None;
                for seg in tag.segments() {
                    let key = (parent_kw, seg.to_owned());
                    let kid = if let Some(&id) = kw_ids.get(&key) {
                        id
                    } else {
                        let id = next_kw_id;
                        next_kw_id += 1;
                        conn.execute(
                            "INSERT INTO AgLibraryKeyword (id_local, id_global, name, parent, includeOnExport)
                             VALUES (?1, ?2, ?3, ?4, 1)",
                            params![id, format!("mr-kw-{id}"), seg, parent_kw],
                        )
                        .map_err(|e| CatalogError::Io(format!("insert AgLibraryKeyword: {e}")))?;
                        kw_ids.insert(key, id);
                        id
                    };
                    parent_kw = Some(kid);
                }
                if let Some(leaf_kw) = parent_kw {
                    conn.execute(
                        "INSERT INTO AgLibraryKeywordImage (id_local, image, tag) VALUES (?1, ?2, ?3)",
                        params![next_kwi_id, master_img_id, leaf_kw],
                    )
                    .map_err(|e| CatalogError::Io(format!("insert AgLibraryKeywordImage: {e}")))?;
                    next_kwi_id += 1;
                }
            }

            // Virtual copy variants.
            if opts.policy.virtual_copies == VirtualCopyPolicy::MultiVariant {
                for variant in asset.variants.values() {
                    if variant.id == master_vid {
                        continue;
                    }
                    let vc_img_id = next_img_id;
                    next_img_id += 1;
                    conn.execute(
                        "INSERT INTO Adobe_images
                         (id_local, id_global, rootFile, masterImage, copyName, rating, pick, colorLabels, fileFormat, orientation, captureTime)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        params![
                            vc_img_id,
                            format!("mr-vc-{}-{vc_img_id}", asset.id.short_hex_8()),
                            file_id,
                            master_img_id,
                            variant.name.clone().unwrap_or_else(|| variant.id.to_string()),
                            rating_val,
                            pick_val,
                            color_lbl,
                            asset.format,
                            ori_str,
                            asset.metadata.capture_time,
                        ],
                    )
                    .map_err(|e| CatalogError::Io(format!("insert VC Adobe_images: {e}")))?;
                    let mut vc_sidecar = XmpSidecar {
                        asset_id: Some(asset.id),
                        look_profile_id: variant.look_profile_id.clone(),
                        edit_delta: (!variant.edit_delta.is_empty())
                            .then(|| variant.edit_delta.clone()),
                        variants: vec![variant.clone()],
                        ..Default::default()
                    };
                    apply_crs_to_sidecar_for_variant(
                        asset.id,
                        variant,
                        &mut vc_sidecar,
                        opts,
                        report,
                    )?;
                    let vc_xml = vc_sidecar.to_xml_string()?;
                    conn.execute(
                        "INSERT INTO Adobe_AdditionalMetadata (id_local, image, xmp) VALUES (?1, ?2, ?3)",
                        params![vc_img_id, vc_img_id, vc_xml],
                    )
                    .map_err(|e| CatalogError::Io(format!("insert VC Adobe_AdditionalMetadata: {e}")))?;
                    vref_to_img_id.insert(
                        VariantRef {
                            asset_id: asset.id,
                            variant_id: variant.id.clone(),
                        },
                        vc_img_id,
                    );
                }
            }
            report.assets_updated += 1;
        }

        // Export collections (`Set`, `Album`, `SmartAlbum`).
        let mut cid_map: BTreeMap<CollectionId, i64> = BTreeMap::new();
        for (idx, col) in collections.iter().enumerate() {
            cid_map.insert(col.id.clone(), (idx + 1) as i64);
        }
        let mut next_ci_id = 1i64;
        for (idx, col) in collections.iter().enumerate() {
            let id_local = (idx + 1) as i64;
            let parent_local = col.parent_id.as_ref().and_then(|p| cid_map.get(p).copied());
            let creation_id = match col.role {
                CollectionRole::Set | CollectionRole::Project | CollectionRole::Group => {
                    "com.adobe.ag.library.group"
                }
                CollectionRole::SmartAlbum => "com.adobe.ag.library.smart_collection",
                CollectionRole::Album => "com.adobe.ag.library.collection",
            };
            conn.execute(
                "INSERT INTO AgLibraryCollection (id_local, creationId, name, parent, systemOnly)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                params![id_local, creation_id, col.name, parent_local],
            )
            .map_err(|e| CatalogError::Io(format!("insert AgLibraryCollection: {e}")))?;

            match &col.kind {
                crate::model::CollectionKind::Static { items } => {
                    for (pos, item) in items.iter().enumerate() {
                        if let Some(&img_id) = vref_to_img_id.get(item) {
                            conn.execute(
                                "INSERT INTO AgLibraryCollectionImage (id_local, collection, image, positionInCollection)
                                 VALUES (?1, ?2, ?3, ?4)",
                                params![next_ci_id, id_local, img_id, pos as f64],
                            )
                            .map_err(|e| CatalogError::Io(format!("insert AgLibraryCollectionImage: {e}")))?;
                            next_ci_id += 1;
                        }
                    }
                }
                crate::model::CollectionKind::Smart { query } => {
                    let json = serde_json::to_string(query)?;
                    conn.execute(
                        "INSERT INTO AgLibraryCollectionContent (id_local, collection, owningModule, content)
                         VALUES (?1, ?2, 'mudroom.smart', ?3)",
                        params![id_local, id_local, json],
                    )
                    .map_err(|e| CatalogError::Io(format!("insert AgLibraryCollectionContent: {e}")))?;
                }
                crate::model::CollectionKind::Container => {}
            }
        }
        Ok(())
    })?;

    if let Some(bak) = backup_path {
        report.warnings.push(format!(
            "verified pre-write backup created at '{}'",
            bak.display()
        ));
    }
    Ok(())
}

fn intern_str(
    conn: &Connection,
    table: &str,
    cache: &mut BTreeMap<String, i64>,
    val: Option<&str>,
) -> Result<Option<i64>> {
    let Some(s) = val.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if let Some(&id) = cache.get(s) {
        return Ok(Some(id));
    }
    let id = (cache.len() + 1) as i64;
    let sql = format!("INSERT INTO \"{table}\" (id_local, value) VALUES (?1, ?2)");
    conn.execute(&sql, params![id, s])
        .map_err(|e| CatalogError::Io(format!("insert {table}: {e}")))?;
    cache.insert(s.to_owned(), id);
    Ok(Some(id))
}

// ---------------------------------------------------------------------------
// 1B. `.lrdata` Smart Previews Index & Standalone Support
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct IndexedSmartPreview {
    lrdata_idx: usize,
    disk_path: PathBuf,
    rel_path: RelPath,
    byte_len: u64,
    mtime_ns: Option<i64>,
}

#[derive(Debug, Default)]
struct SmartPreviewIndex {
    lrdata_roots: Vec<(PathBuf, EndpointUri)>,
    by_uuid: BTreeMap<String, IndexedSmartPreview>,
    pyramid_aliases: BTreeMap<String, String>,
}

impl SmartPreviewIndex {
    fn find_for_file(
        &self,
        file_id_global: &str,
        image_uuids: &[&str],
    ) -> Option<&IndexedSmartPreview> {
        let mut keys = Vec::new();
        if !file_id_global.trim().is_empty() {
            keys.push(file_id_global.trim().to_ascii_lowercase());
        }
        for iu in image_uuids {
            let low = iu.trim().to_ascii_lowercase();
            if !low.is_empty() && !keys.contains(&low) {
                keys.push(low);
            }
        }
        for k in &keys {
            if let Some(entry) = self.by_uuid.get(k) {
                return Some(entry);
            }
            if let Some(alias) = self.pyramid_aliases.get(k)
                && let Some(entry) = self.by_uuid.get(alias)
            {
                return Some(entry);
            }
        }
        None
    }
}

fn discover_smart_preview_lrdata_dirs(catalog_dir: &Path, db_path: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();

    let db_stem = db_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);

    if let Some(stem) = db_path.file_stem().and_then(|s| s.to_str()) {
        for cand in [
            catalog_dir.join(format!("{stem} Smart Previews.lrdata")),
            catalog_dir.join(format!("{stem}.lrdata")),
        ] {
            if cand.is_dir() && seen.insert(cand.clone()) {
                dirs.push(cand);
            }
        }
    }
    let generic = catalog_dir.join("Smart Previews.lrdata");
    if generic.is_dir() && seen.insert(generic.clone()) {
        dirs.push(generic);
    }

    if let Some(ref stem_low) = db_stem
        && let Ok(rd) = fs::read_dir(catalog_dir)
    {
        let mut extra: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("lrdata"))
            })
            .collect();
        extra.sort();
        for p in extra {
            if seen.contains(&p) {
                continue;
            }
            let name_low = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            // Scope to the target catalog's stem and skip non-smart `Previews.lrdata` / `Helper.lrdata`.
            let matches_stem = name_low.starts_with(stem_low);
            let is_non_smart_cache = (name_low.ends_with("previews.lrdata")
                || name_low.ends_with("helper.lrdata"))
                && !name_low.contains("smart");
            if matches_stem && !is_non_smart_cache && name_low.contains("smart") {
                seen.insert(p.clone());
                dirs.push(p);
            }
        }
    }
    dirs
}

fn load_smart_preview_index(
    catalog_dir: &Path,
    db_path: &Path,
    ignore_locks: bool,
    report: &mut ConversionReport,
) -> Result<SmartPreviewIndex> {
    let mut index = SmartPreviewIndex::default();
    let lrdata_dirs = discover_smart_preview_lrdata_dirs(catalog_dir, db_path);
    for lrdata_dir in lrdata_dirs {
        ensure_package_unlocked(&lrdata_dir, ignore_locks, report)?;
        let lrdata_idx = index.lrdata_roots.len();
        let ep_uri = dir_endpoint_uri(&lrdata_dir)?;
        index.lrdata_roots.push((lrdata_dir.clone(), ep_uri));

        let rp_db = lrdata_dir.join("root-pixels.db");
        if rp_db.is_file() {
            ensure_path_inside_root(&lrdata_dir, &rp_db)?;
            let (conn, _guard) = open_sqlite_readonly(&rp_db, ignore_locks, report)?;
            if sqlite_table_exists(&conn, "Pyramid") {
                let cols = sqlite_table_columns(&conn, "Pyramid");
                let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
                let sql = format!(
                    "SELECT {}, {}, {} FROM Pyramid",
                    opt("uuid"),
                    opt("pyramidUuid"),
                    opt("relativePath"),
                );
                if let Ok(mut stmt) = conn.prepare(&sql)
                    && let Ok(rows) = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    })
                {
                    for r in rows.flatten() {
                        let (uuid_opt, pyr_opt, rel_opt) = r;
                        if let Some(uuid) = uuid_opt.map(|s| s.trim().to_ascii_lowercase())
                            && !uuid.is_empty()
                        {
                            if let Some(pyr) = pyr_opt
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                            {
                                index.pyramid_aliases.insert(uuid.clone(), pyr);
                            } else if let Some(rel) = rel_opt.filter(|s| !s.trim().is_empty()) {
                                match sanitize_rel_path(&rel) {
                                    Ok(safe_rel) => {
                                        let (stem, _) = safe_rel.stem_and_ext();
                                        if !stem.is_empty() {
                                            index
                                                .pyramid_aliases
                                                .insert(uuid, stem.to_ascii_lowercase());
                                        }
                                    }
                                    Err(err) => {
                                        report.warnings.push(format!(
                                            "ignored unsafe Pyramid.relativePath '{}' in '{}': {err}",
                                            rel,
                                            rp_db.display()
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut dng_paths = Vec::new();
        for entry in WalkDir::new(&lrdata_dir).follow_links(false) {
            let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
            if entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("dng"))
            {
                dng_paths.push(entry.path().to_path_buf());
            }
        }
        dng_paths.sort();

        for dng_path in dng_paths {
            ensure_path_inside_root(&lrdata_dir, &dng_path)?;
            let rel_os = dng_path
                .strip_prefix(&lrdata_dir)
                .map_err(|e| CatalogError::Io(e.to_string()))?;
            let rel_path = sanitize_rel_path(&rel_os.to_string_lossy())?;
            let meta = fs::metadata(&dng_path)?;
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_nanos()).ok());
            if let Some(stem) = dng_path.file_stem().and_then(|s| s.to_str()) {
                let key = stem.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    index.by_uuid.entry(key).or_insert(IndexedSmartPreview {
                        lrdata_idx,
                        disk_path: dng_path,
                        rel_path,
                        byte_len: meta.len(),
                        mtime_ns,
                    });
                }
            }
        }
    }
    Ok(index)
}

fn probe_smart_preview_entry(
    index: &SmartPreviewIndex,
    entry: &IndexedSmartPreview,
) -> Result<ProbedSmartPreview> {
    let (_, ep_uri) = &index.lrdata_roots[entry.lrdata_idx];
    let mut fp = match probe_media_file(&entry.disk_path, None) {
        Ok(probed) => probed.fingerprint,
        Err(_) => CaptureFingerprint::default(),
    };
    // Never overwrite the offline original's filename with `<id_global>.dng`.
    fp.original_filename = None;

    let skip_jpeg = fp.dhash_64.is_some() && fp.phash_64.is_some();
    let emb = extract_embedded_jpeg_hashes_and_xmp(&entry.disk_path, skip_jpeg);
    if fp.pixel_width.is_none() {
        fp.pixel_width = emb.width;
    }
    if fp.pixel_height.is_none() {
        fp.pixel_height = emb.height;
    }
    if fp.dhash_64.is_none() {
        fp.dhash_64 = emb.dhash_64;
    }
    if fp.phash_64.is_none() {
        fp.phash_64 = emb.phash_64;
    }
    if let Some(ref xmp) = emb.embedded_xmp {
        enrich_fingerprint_from_xmp(&mut fp, xmp);
    }
    fp.sanitize();

    Ok(ProbedSmartPreview {
        binding: LocationBinding {
            endpoint_uri: ep_uri.clone(),
            rel_path: entry.rel_path.clone(),
            role: LocationRole::SmartPreview,
            present: true,
            byte_len: Some(entry.byte_len),
            mtime_ns: entry.mtime_ns,
            sidecar_path: None,
            sidecar_blake3: None,
        },
        fingerprint: fp,
        embedded_xmp: emb.embedded_xmp,
    })
}

#[derive(Debug, Clone)]
struct IndexedStandardPreview {
    lrdata_idx: usize,
    disk_path: PathBuf,
    rel_path: RelPath,
    byte_len: u64,
    mtime_ns: Option<i64>,
    orientation: Option<Orientation>,
}

#[derive(Debug, Default)]
struct StandardPreviewIndex {
    lrdata_roots: Vec<(PathBuf, EndpointUri)>,
    by_key: BTreeMap<String, IndexedStandardPreview>,
    by_image_id: BTreeMap<i64, String>,
    uuid_aliases: BTreeMap<String, String>,
}

impl StandardPreviewIndex {
    fn find_for_file(
        &self,
        file_id_global: &str,
        image_uuids: &[&str],
        image_ids: &[i64],
    ) -> Option<&IndexedStandardPreview> {
        for img_id in image_ids {
            if let Some(key) = self.by_image_id.get(img_id)
                && let Some(entry) = self.by_key.get(key)
            {
                return Some(entry);
            }
        }
        let mut keys = Vec::new();
        if !file_id_global.trim().is_empty() {
            keys.push(file_id_global.trim().to_ascii_lowercase());
        }
        for iu in image_uuids {
            let low = iu.trim().to_ascii_lowercase();
            if !low.is_empty() && !keys.contains(&low) {
                keys.push(low);
            }
        }
        for k in &keys {
            if let Some(entry) = self.by_key.get(k) {
                return Some(entry);
            }
            if let Some(alias) = self.uuid_aliases.get(k)
                && let Some(entry) = self.by_key.get(alias)
            {
                return Some(entry);
            }
        }
        None
    }
}

fn discover_standard_preview_lrdata_dirs(catalog_dir: &Path, db_path: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();

    let db_stem = db_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);

    if let Some(stem) = db_path.file_stem().and_then(|s| s.to_str()) {
        let cand = catalog_dir.join(format!("{stem} Previews.lrdata"));
        if cand.is_dir() && seen.insert(cand.clone()) {
            dirs.push(cand);
        }
    }
    let generic = catalog_dir.join("Previews.lrdata");
    if generic.is_dir() && seen.insert(generic.clone()) {
        dirs.push(generic);
    }

    if let Some(ref stem_low) = db_stem
        && let Ok(rd) = fs::read_dir(catalog_dir)
    {
        let mut extra: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("lrdata"))
            })
            .collect();
        extra.sort();
        for p in extra {
            if seen.contains(&p) {
                continue;
            }
            let name_low = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if name_low.starts_with(stem_low)
                && name_low.ends_with("previews.lrdata")
                && !name_low.ends_with("smart previews.lrdata")
                && !name_low.contains("helper")
            {
                seen.insert(p.clone());
                dirs.push(p);
            }
        }
    }
    dirs
}

fn load_standard_preview_index(
    catalog_dir: &Path,
    db_path: &Path,
    ignore_locks: bool,
    report: &mut ConversionReport,
) -> Result<StandardPreviewIndex> {
    let mut index = StandardPreviewIndex::default();
    let lrdata_dirs = discover_standard_preview_lrdata_dirs(catalog_dir, db_path);
    for lrdata_dir in lrdata_dirs {
        populate_standard_preview_dir(&mut index, &lrdata_dir, ignore_locks, report)?;
    }
    Ok(index)
}

fn populate_standard_preview_dir(
    index: &mut StandardPreviewIndex,
    lrdata_dir: &Path,
    ignore_locks: bool,
    report: &mut ConversionReport,
) -> Result<()> {
    ensure_package_unlocked(lrdata_dir, ignore_locks, report)?;
    let lrdata_idx = index.lrdata_roots.len();
    let ep_uri = dir_endpoint_uri(lrdata_dir)?;
    index.lrdata_roots.push((lrdata_dir.to_path_buf(), ep_uri));

    struct CacheImageRow {
        uuid: String,
        digest: Option<String>,
        orientation: Option<Orientation>,
    }
    let mut db_image_rows: Vec<CacheImageRow> = Vec::new();

    let previews_db = lrdata_dir.join("previews.db");
    if previews_db.is_file() {
        ensure_path_inside_root(lrdata_dir, &previews_db)?;
        let (conn, _guard) = open_sqlite_readonly(&previews_db, ignore_locks, report)?;
        if sqlite_table_exists(&conn, "ImageCacheEntry") {
            let cols = sqlite_table_columns(&conn, "ImageCacheEntry");
            let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
            let sql = format!(
                "SELECT {}, {}, {}, {} FROM ImageCacheEntry",
                opt("imageId"),
                opt("uuid"),
                opt("digest"),
                opt("orientation"),
            );
            if let Ok(mut stmt) = conn.prepare(&sql)
                && let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
            {
                for r in rows.flatten() {
                    let (img_id_opt, uuid_opt, digest_opt, ori_opt) = r;
                    if let Some(uuid) = uuid_opt
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                    {
                        let digest = digest_opt
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty());
                        let orientation = ori_opt.as_deref().and_then(parse_lr_orientation);
                        if let Some(ref dig) = digest {
                            let composite = format!("{uuid}-{dig}");
                            index.uuid_aliases.insert(uuid.clone(), composite.clone());
                            if let Some(img_id) = img_id_opt {
                                index.by_image_id.insert(img_id, composite);
                            }
                        } else if let Some(img_id) = img_id_opt {
                            index.by_image_id.insert(img_id, uuid.clone());
                        }
                        db_image_rows.push(CacheImageRow {
                            uuid,
                            digest,
                            orientation,
                        });
                    }
                }
            }
        }
        if sqlite_table_exists(&conn, "Pyramid") {
            let cols = sqlite_table_columns(&conn, "Pyramid");
            let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
            let sql = format!(
                "SELECT {}, {}, {}, {} FROM Pyramid",
                opt("uuid"),
                opt("digest"),
                opt("pyramidUuid"),
                opt("relativePath"),
            );
            if let Ok(mut stmt) = conn.prepare(&sql)
                && let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
            {
                for r in rows.flatten() {
                    let (uuid_opt, dig_opt, pyr_opt, rel_opt) = r;
                    if let Some(uuid) = uuid_opt
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                    {
                        if let Some(dig) = dig_opt
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                        {
                            let composite = format!("{uuid}-{dig}");
                            index.uuid_aliases.entry(uuid).or_insert(composite);
                        } else if let Some(pyr) = pyr_opt
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                        {
                            index.uuid_aliases.entry(uuid).or_insert(pyr);
                        } else if let Some(rel) = rel_opt.filter(|s| !s.trim().is_empty())
                            && let Ok(safe_rel) = sanitize_rel_path(&rel)
                        {
                            let (stem, _) = safe_rel.stem_and_ext();
                            if !stem.is_empty() {
                                index
                                    .uuid_aliases
                                    .entry(uuid)
                                    .or_insert_with(|| stem.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut lrprev_paths = Vec::new();
    for entry in WalkDir::new(lrdata_dir).follow_links(false) {
        let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
        if entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("lrprev"))
        {
            lrprev_paths.push(entry.path().to_path_buf());
        }
    }
    lrprev_paths.sort();

    let mut ori_by_key: BTreeMap<String, Orientation> = BTreeMap::new();
    for CacheImageRow {
        uuid,
        digest,
        orientation: ori_opt,
    } in db_image_rows
    {
        if let Some(ori) = ori_opt {
            if let Some(dig) = digest {
                ori_by_key.insert(format!("{uuid}-{dig}"), ori);
            }
            ori_by_key.entry(uuid).or_insert(ori);
        }
    }

    for lrprev_path in lrprev_paths {
        ensure_path_inside_root(lrdata_dir, &lrprev_path)?;
        let rel_os = lrprev_path
            .strip_prefix(lrdata_dir)
            .map_err(|e| CatalogError::Io(e.to_string()))?;
        let rel_path = sanitize_rel_path(&rel_os.to_string_lossy())?;
        let meta = fs::metadata(&lrprev_path)?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok());
        if let Some(stem) = lrprev_path.file_stem().and_then(|s| s.to_str()) {
            let key = stem.trim().to_ascii_lowercase();
            if !key.is_empty() {
                let orientation = ori_by_key.get(&key).copied().or_else(|| {
                    key.rsplit_once('-')
                        .and_then(|(u, _)| ori_by_key.get(u).copied())
                });
                let indexed = IndexedStandardPreview {
                    lrdata_idx,
                    disk_path: lrprev_path,
                    rel_path,
                    byte_len: meta.len(),
                    mtime_ns,
                    orientation,
                };
                index.by_key.entry(key.clone()).or_insert(indexed);
                // Real `.lrprev` filenames are `<uuid>-<digest>.lrprev`; also allow lookup by `<uuid>` when `-` separates digest.
                if let Some((prefix, suffix)) = key.rsplit_once('-')
                    && !prefix.is_empty()
                    && suffix.len() >= 16
                    && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    index.uuid_aliases.entry(prefix.to_owned()).or_insert(key);
                }
            }
        }
    }

    Ok(())
}

fn probe_standard_preview_entry(
    index: &StandardPreviewIndex,
    entry: &IndexedStandardPreview,
) -> Result<ProbedStandardPreview> {
    let (_, ep_uri) = &index.lrdata_roots[entry.lrdata_idx];
    let emb = extract_embedded_jpeg_hashes_and_xmp(&entry.disk_path, false);
    let mut fp = CaptureFingerprint {
        pixel_width: emb.width,
        pixel_height: emb.height,
        dhash_64: emb.dhash_64,
        phash_64: emb.phash_64,
        ..CaptureFingerprint::default()
    };
    if let Some(ref xmp) = emb.embedded_xmp {
        enrich_fingerprint_from_xmp(&mut fp, xmp);
    }
    fp.sanitize();

    Ok(ProbedStandardPreview {
        binding: LocationBinding {
            endpoint_uri: ep_uri.clone(),
            rel_path: entry.rel_path.clone(),
            role: LocationRole::PreviewCache,
            present: true,
            byte_len: Some(entry.byte_len),
            mtime_ns: entry.mtime_ns,
            sidecar_path: None,
            sidecar_blake3: None,
        },
        fingerprint: fp,
    })
}

fn import_lrdata_standalone(
    lrdata_dir: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    ensure_package_unlocked(lrdata_dir, opts.ignore_locks, report)?;
    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    if opts.previews == PreviewImportMode::None {
        return Ok(ImportOutput {
            state,
            report: report.clone(),
        });
    }

    let mut index = SmartPreviewIndex::default();
    let ep_uri = dir_endpoint_uri(lrdata_dir)?;
    index.lrdata_roots.push((lrdata_dir.to_path_buf(), ep_uri));

    let mut dng_paths = Vec::new();
    if opts.previews.include_smart() {
        for entry in WalkDir::new(lrdata_dir).follow_links(false) {
            let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
            if entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("dng"))
            {
                dng_paths.push(entry.path().to_path_buf());
            }
        }
        dng_paths.sort();
    }

    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    for dng_path in dng_paths {
        ensure_path_inside_root(lrdata_dir, &dng_path)?;
        let rel_os = dng_path
            .strip_prefix(lrdata_dir)
            .map_err(|e| CatalogError::Io(e.to_string()))?;
        let rel_path = sanitize_rel_path(&rel_os.to_string_lossy())?;
        let meta = fs::metadata(&dng_path)?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok());
        let stem = dng_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(rel_path.as_str());
        let entry = IndexedSmartPreview {
            lrdata_idx: 0,
            disk_path: dng_path.clone(),
            rel_path: rel_path.clone(),
            byte_len: meta.len(),
            mtime_ns,
        };
        let sp = probe_smart_preview_entry(&index, &entry)?;
        let asset_id = offline_surrogate_id("lrdata", stem);
        let sidecar = sp.embedded_xmp.clone().unwrap_or_default();
        let is_new = !state.assets.contains_key(&AssetKey(asset_id));
        apply_sidecar_to_state(
            &mut state,
            &mut clock,
            now_ms,
            ImportedAssetInfo {
                asset_id,
                byte_len: None,
                format: Some("DNG".to_owned()),
                pair_key: None,
                location: Some(sp.binding),
            },
            &sidecar,
        )?;
        mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
        let mut fp = sp.fingerprint;
        if fp.external_id.is_none() {
            fp.external_id = Some(stem.to_owned());
        }
        fp.sanitize();
        if !fp.is_empty() {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetCaptureFingerprint {
                    asset_id,
                    fingerprint: fp,
                },
            )?;
            state.apply_event(&ev)?;
        }
        report.assets_processed += 1;
        if is_new {
            report.assets_created += 1;
        } else {
            report.assets_updated += 1;
        }
    }

    if opts.previews.include_standard() {
        let mut std_idx = StandardPreviewIndex::default();
        populate_standard_preview_dir(&mut std_idx, lrdata_dir, opts.ignore_locks, report)?;
        let mut seen_paths = BTreeSet::new();
        for (key, entry) in &std_idx.by_key {
            if !seen_paths.insert(entry.disk_path.clone()) {
                continue;
            }
            let probed = probe_standard_preview_entry(&std_idx, entry)?;
            let ext_key = key
                .rsplit_once('-')
                .and_then(|(u, s)| {
                    if !u.is_empty() && s.len() >= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                        Some(u)
                    } else {
                        None
                    }
                })
                .unwrap_or(key.as_str());
            let asset_id = offline_surrogate_id("lrdata", ext_key);
            let is_new = !state.assets.contains_key(&AssetKey(asset_id));
            if is_new {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::UpsertAsset {
                        asset_id,
                        byte_len: None,
                        format: Some("JPG".to_owned()),
                        pair_key: None,
                    },
                )?;
                state.apply_event(&ev)?;
                mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
            }
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertLocation {
                    asset_id,
                    binding: probed.binding,
                },
            )?;
            state.apply_event(&ev)?;
            if is_new && let Some(ori) = entry.orientation {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetCaptureInfo {
                        asset_id,
                        capture_time: None,
                        camera_make: None,
                        camera_model: None,
                        lens: None,
                        orientation: Some(ori),
                        gps: None,
                    },
                )?;
                state.apply_event(&ev)?;
            } else if !is_new
                && let Some(ori) = entry.orientation
                && let Some(existing) = state.get_asset(asset_id)
                && existing.metadata.orientation.is_none()
            {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetCaptureInfo {
                        asset_id,
                        capture_time: existing.metadata.capture_time.clone(),
                        camera_make: existing.metadata.camera_make.clone(),
                        camera_model: existing.metadata.camera_model.clone(),
                        lens: existing.metadata.lens.clone(),
                        orientation: Some(ori),
                        gps: existing.metadata.gps,
                    },
                )?;
                state.apply_event(&ev)?;
            }
            let mut fp = probed.fingerprint;
            if fp.external_id.is_none() {
                fp.external_id = Some(ext_key.to_owned());
            }
            fp.sanitize();
            if !fp.is_empty() {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetCaptureFingerprint {
                        asset_id,
                        fingerprint: fp,
                    },
                )?;
                state.apply_event(&ev)?;
            }
            report.assets_processed += 1;
            if is_new {
                report.assets_created += 1;
            } else {
                report.assets_updated += 1;
            }
        }
    }

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

// ---------------------------------------------------------------------------
// 2. Lightroom Cloud (`.lrlibrary`) Read-Only Package Importer
// ---------------------------------------------------------------------------

fn has_unambiguous_mcat_in_root(root: &Path) -> bool {
    if root.join("managed catalog.mcat").is_file() || root.join("library.mcat").is_file() {
        return true;
    }
    fs::read_dir(root).is_ok_and(|rd| {
        rd.flatten().any(|e| {
            let p = e.path();
            p.is_file()
                && p.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("mcat"))
        })
    })
}

fn is_lrlibrary_manifest_file(p: &Path) -> bool {
    if !p.is_file() {
        return false;
    }
    let name_low = p
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if name_low == "lrlibrary.json" {
        return true;
    }
    // Outside an explicit `.lrlibrary` dir, sniff JSON manifests to avoid colliding with
    // Mudroom's own `manifest.json` or Apple Photos' `manifest.json`.
    let Ok(raw) = read_limited_string(p, "lrlibrary manifest sniff", 256 * 1024) else {
        return false;
    };
    let Ok(JsonValue::Object(obj)) = serde_json::from_str::<JsonValue>(&raw) else {
        return false;
    };
    // Reject ApplePhotosManifest (`{ schema_version, albums, assets: [{ rel_path, uuid }] }`).
    if obj.contains_key("schema_version") {
        return false;
    }
    let Some(assets) = obj.get("assets").and_then(JsonValue::as_array) else {
        return false;
    };
    if assets.iter().take(4).any(|a| {
        a.as_object().is_some_and(|ao| {
            ao.contains_key("payload")
                || ao.contains_key("smart_preview_path")
                || ao.contains_key("smart_preview_rel_path")
                || ao.contains_key("original_rel_path")
                || ao.contains_key("develop_xmp")
                || ao.contains_key("crs")
                || ao.contains_key("develop")
                || ao.contains_key("develop_settings")
        })
    }) {
        return true;
    }
    if assets.is_empty()
        && let Some(albs) = obj
            .get("albums")
            .or_else(|| obj.get("collections"))
            .and_then(JsonValue::as_array)
    {
        return albs.iter().take(4).any(|alb| {
            alb.as_object().is_some_and(|ao| {
                ao.contains_key("asset_ids")
                    || ao.contains_key("payload")
                    || ao.contains_key("subtype")
            })
        });
    }
    false
}

pub(crate) fn is_lrlibrary_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lrlibrary"))
    {
        return true;
    }
    if is_lightroom_downloader_split_tree(path) {
        return false;
    }
    let check_root = |root: &Path| -> bool {
        has_unambiguous_mcat_in_root(root)
            || ["lrlibrary.json", "library.json", "manifest.json"]
                .iter()
                .any(|n| is_lrlibrary_manifest_file(&root.join(n)))
    };
    if check_root(path) {
        return true;
    }
    if let Ok(rd) = fs::read_dir(path) {
        for e in rd.flatten() {
            let sub = e.path();
            if sub.is_dir()
                && !sub
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lrlibrary"))
                && check_root(&sub)
            {
                return true;
            }
        }
    }
    false
}

fn is_lrlibrary_metadata_file(path: &Path) -> bool {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    lower == "managed catalog.mcat" || lower.ends_with(".mcat")
}

fn find_enclosing_lrlibrary_root(file: &Path) -> Option<PathBuf> {
    // First pass: prefer the enclosing `.lrlibrary` ancestor so subdirs like `acct-1234/`
    // do not shadow the outer package's lock checks.
    let mut cur = file.parent()?;
    for _ in 0..4 {
        if cur
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lrlibrary"))
        {
            return Some(cur.to_path_buf());
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    let mut cur = file.parent()?;
    for _ in 0..4 {
        if is_lrlibrary_dir(cur) {
            return Some(cur.to_path_buf());
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    file.parent().map(Path::to_path_buf)
}

fn has_child_dir_ci(dir: &Path, target: &str) -> bool {
    fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten().any(|e| {
            e.path().is_dir()
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
        })
    })
}

fn has_any_preview_dir(dir: &Path) -> bool {
    has_child_dir_ci(dir, "previews")
        || has_child_dir_ci(dir, "smart_previews")
        || has_child_dir_ci(dir, "Smart Previews")
        || has_child_dir_ci(dir, "proxies")
}

fn find_lrlibrary_sqlite_in_root(root: &Path) -> Option<PathBuf> {
    let direct_candidates = [
        "managed catalog.mcat",
        "catalog.db",
        "metadata.db",
        "library.mcat",
    ];
    for name in direct_candidates {
        let p = root.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(rd) = fs::read_dir(root) {
        let mut mcats: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("mcat"))
            })
            .collect();
        mcats.sort();
        if let Some(first) = mcats.into_iter().next() {
            return Some(first);
        }
    }
    None
}

fn find_lrlibrary_manifest_in_root(root: &Path) -> Option<PathBuf> {
    for name in [
        "manifest.json",
        "library.json",
        "lrlibrary.json",
        "catalog.json",
    ] {
        let p = root.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn find_lrlibrary_content_root(pkg_dir: &Path) -> Option<PathBuf> {
    if find_lrlibrary_sqlite_in_root(pkg_dir).is_some()
        || find_lrlibrary_manifest_in_root(pkg_dir).is_some()
        || has_child_dir_ci(pkg_dir, "originals")
        || has_any_preview_dir(pkg_dir)
    {
        return Some(pkg_dir.to_path_buf());
    }
    if let Ok(rd) = fs::read_dir(pkg_dir) {
        let mut subdirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();
        for sub in subdirs {
            if find_lrlibrary_sqlite_in_root(&sub).is_some()
                || find_lrlibrary_manifest_in_root(&sub).is_some()
                || has_child_dir_ci(&sub, "originals")
                || has_any_preview_dir(&sub)
            {
                return Some(sub);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
struct LrCloudAssetRecord {
    id: String,
    original_filename: Option<String>,
    original_rel_path: Option<String>,
    preview_rel_path: Option<String>,
    preview_is_smart: bool,
    xmp_rel_path: Option<String>,
    inline_xmp: Option<String>,
    capture_time: Option<String>,
    rating: Option<i8>,
    flag: Option<Flag>,
    color_label: Option<String>,
    title: Option<String>,
    description: Option<String>,
    camera_make: Option<String>,
    camera_model: Option<String>,
    camera_serial: Option<String>,
    lens: Option<String>,
    xmp_document_id: Option<String>,
    xmp_original_document_id: Option<String>,
    keywords: Vec<String>,
    crs_sliders: BTreeMap<String, f64>,
    crs_raw_json: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct LrCloudAlbumRecord {
    id: String,
    name: String,
    parent_id: Option<String>,
    is_folder: bool,
    asset_ids: Vec<String>,
}

fn parse_flag_value(raw: &str) -> Option<Flag> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "pick" | "picked" | "true" => Some(Flag::Pick),
        "-1" | "reject" | "rejected" => Some(Flag::Reject),
        "0" | "none" | "unflagged" | "" => Some(Flag::None),
        _ => None,
    }
}

fn parse_crs_json_map(
    obj: &serde_json::Map<String, JsonValue>,
    out_sliders: &mut BTreeMap<String, f64>,
) {
    for (k, v) in obj {
        let clean_k = k.strip_prefix("crs:").unwrap_or(k);
        if let Some(num) = v.as_f64().filter(|n| n.is_finite()) {
            out_sliders.insert(clean_k.to_owned(), num);
        } else if let Some(s) = v.as_str()
            && let Ok(num) = s.trim().parse::<f64>()
            && num.is_finite()
        {
            out_sliders.insert(clean_k.to_owned(), num);
        }
    }
}

fn edit_delta_from_crs_sliders(sliders: &BTreeMap<String, f64>) -> Result<Option<EditDelta>> {
    let mut delta = EditDelta::default();
    let get = |k: &str| sliders.get(k).copied().filter(|v| v.is_finite());
    if populate_edit_delta_from_lookup(get, &mut delta) {
        delta.validate()?;
        Ok(Some(delta))
    } else {
        Ok(None)
    }
}

fn json_str_field<'a>(
    obj: &'a serde_json::Map<String, JsonValue>,
    keys: &[&str],
) -> Option<&'a str> {
    for k in keys {
        if let Some(v) = obj.get(*k).and_then(JsonValue::as_str) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn parse_lrlibrary_asset_json(val: &JsonValue) -> Option<LrCloudAssetRecord> {
    let obj = val.as_object()?;
    let payload = obj.get("payload").and_then(JsonValue::as_object);
    let get_str = |keys: &[&str]| -> Option<String> {
        json_str_field(obj, keys)
            .or_else(|| payload.and_then(|p| json_str_field(p, keys)))
            .map(ToOwned::to_owned)
    };

    let id = get_str(&["id", "uuid", "asset_id", "id_global"])?;
    let import_src = payload
        .and_then(|p| p.get("importSource"))
        .and_then(JsonValue::as_object);
    let original_filename = get_str(&[
        "original_filename",
        "file_name",
        "filename",
        "originalFilename",
    ])
    .or_else(|| {
        import_src
            .and_then(|s| json_str_field(s, &["fileName", "filename"]))
            .map(ToOwned::to_owned)
    });
    let original_rel_path = get_str(&["original_path", "original_rel_path", "rel_path", "path"]);
    let smart_prev = get_str(&["smart_preview_path", "smart_preview_rel_path"]);
    let preview_rel_path = smart_prev
        .clone()
        .or_else(|| get_str(&["preview_path", "preview_rel_path", "proxy_path"]));
    let preview_is_smart = smart_prev.is_some()
        || preview_rel_path
            .as_deref()
            .is_some_and(|p| p.to_ascii_lowercase().ends_with(".dng"));

    let rating = obj
        .get("rating")
        .or_else(|| payload.and_then(|p| p.get("rating")))
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
        .and_then(|r| i8::try_from(r).ok())
        .filter(|r| (-1..=5).contains(r));

    let flag = obj
        .get("flag")
        .or_else(|| obj.get("pick"))
        .or_else(|| payload.and_then(|p| p.get("flag").or_else(|| p.get("pick"))))
        .and_then(|v| {
            if let Some(s) = v.as_str() {
                parse_flag_value(s)
            } else if let Some(n) = v.as_i64() {
                match n {
                    1 => Some(Flag::Pick),
                    -1 => Some(Flag::Reject),
                    _ => Some(Flag::None),
                }
            } else {
                None
            }
        });

    let mut keywords = Vec::new();
    for kw_key in ["keywords", "tags"] {
        if let Some(arr) = obj
            .get(kw_key)
            .or_else(|| payload.and_then(|p| p.get(kw_key)))
            .and_then(JsonValue::as_array)
        {
            for item in arr {
                if let Some(s) = item.as_str()
                    && !s.trim().is_empty()
                {
                    keywords.push(s.trim().to_owned());
                }
            }
        }
    }

    let mut crs_sliders = BTreeMap::new();
    let mut crs_raw_json = None;
    for dev_key in ["crs", "develop", "develop_settings"] {
        if let Some(dev_obj) = obj
            .get(dev_key)
            .or_else(|| payload.and_then(|p| p.get(dev_key)))
            .and_then(JsonValue::as_object)
        {
            parse_crs_json_map(dev_obj, &mut crs_sliders);
            if crs_raw_json.is_none() {
                crs_raw_json = serde_json::to_string(dev_obj).ok();
            }
        }
    }

    Some(LrCloudAssetRecord {
        id,
        original_filename,
        original_rel_path,
        preview_rel_path,
        preview_is_smart,
        xmp_rel_path: get_str(&["xmp_path", "xmp_rel_path"]),
        inline_xmp: get_str(&["xmp", "develop_xmp"]),
        capture_time: get_str(&["capture_time", "capture_date", "captureDate", "userCreated"]),
        rating,
        flag,
        color_label: get_str(&["color_label", "label", "colorLabel"]),
        title: get_str(&["title"]),
        description: get_str(&["description", "caption"]),
        camera_make: get_str(&["camera_make", "make"]),
        camera_model: get_str(&["camera_model", "model"]),
        camera_serial: get_str(&["camera_serial", "serial"]),
        lens: get_str(&["lens"]),
        xmp_document_id: get_str(&["xmp_document_id", "document_id"]),
        xmp_original_document_id: get_str(&["xmp_original_document_id", "original_document_id"]),
        keywords,
        crs_sliders,
        crs_raw_json,
    })
}

fn load_lrlibrary_from_manifest(
    manifest_path: &Path,
    assets_map: &mut BTreeMap<String, LrCloudAssetRecord>,
    albums: &mut Vec<LrCloudAlbumRecord>,
) -> Result<()> {
    let raw = read_limited_string(manifest_path, "lrlibrary manifest", 64 * 1024 * 1024)?;
    let val: JsonValue = serde_json::from_str(&raw)
        .map_err(|e| CatalogError::Json(format!("parse '{}': {e}", manifest_path.display())))?;
    let Some(root_obj) = val.as_object() else {
        return Ok(());
    };
    if let Some(arr) = root_obj.get("assets").and_then(JsonValue::as_array) {
        for item in arr {
            if let Some(rec) = parse_lrlibrary_asset_json(item) {
                assets_map.insert(rec.id.clone(), rec);
            }
        }
    }
    if let Some(arr) = root_obj
        .get("albums")
        .or_else(|| root_obj.get("collections"))
        .and_then(JsonValue::as_array)
    {
        for (idx, item) in arr.iter().enumerate() {
            let Some(aobj) = item.as_object() else {
                continue;
            };
            let id = json_str_field(aobj, &["id", "uuid", "album_id"])
                .map_or_else(|| format!("album-{}", idx + 1), ToOwned::to_owned);
            let Some(name) = json_str_field(aobj, &["name", "title"]) else {
                continue;
            };
            let parent_id = json_str_field(aobj, &["parent_id", "parent"]).map(ToOwned::to_owned);
            let is_folder = aobj
                .get("is_folder")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false)
                || json_str_field(aobj, &["type", "subtype"]).is_some_and(|t| {
                    t.eq_ignore_ascii_case("folder") || t.eq_ignore_ascii_case("set")
                });
            let mut asset_ids = Vec::new();
            for list_key in ["asset_ids", "assets", "items"] {
                if let Some(list) = aobj.get(list_key).and_then(JsonValue::as_array) {
                    for el in list {
                        if let Some(s) = el.as_str()
                            && !s.trim().is_empty()
                        {
                            asset_ids.push(s.trim().to_owned());
                        }
                    }
                }
            }
            albums.push(LrCloudAlbumRecord {
                id,
                name: name.to_owned(),
                parent_id,
                is_folder,
                asset_ids,
            });
        }
    }
    Ok(())
}

fn non_empty_opt(s: Option<String>) -> Option<String> {
    s.and_then(|v| {
        let t = v.trim();
        (!t.is_empty()).then(|| t.to_owned())
    })
}

fn load_lrlibrary_from_sqlite(
    conn: &Connection,
    assets_map: &mut BTreeMap<String, LrCloudAssetRecord>,
    albums: &mut Vec<LrCloudAlbumRecord>,
    report: &mut ConversionReport,
) -> Result<()> {
    let asset_table = [
        "assets",
        "AgLibraryAsset",
        "OzAsset",
        "catalog_assets",
        "media",
    ]
    .into_iter()
    .find(|t| sqlite_table_exists(conn, t));

    if let Some(tbl) = asset_table {
        let cols = sqlite_table_columns(conn, tbl);
        let pick_col = |cands: &[&'static str]| -> &'static str {
            cands
                .iter()
                .copied()
                .find(|c| cols.contains(*c))
                .unwrap_or("NULL")
        };
        let id_col = pick_col(&["id", "uuid", "asset_id", "id_global"]);
        if id_col != "NULL" {
            let sql = format!(
                "SELECT {id_col}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM \"{tbl}\"",
                pick_col(&[
                    "original_filename",
                    "file_name",
                    "filename",
                    "originalFilename"
                ]),
                pick_col(&["original_path", "original_rel_path", "rel_path"]),
                pick_col(&["smart_preview_path", "smart_preview_rel_path"]),
                pick_col(&["preview_path", "preview_rel_path", "proxy_path"]),
                pick_col(&["xmp_path", "xmp_rel_path"]),
                pick_col(&["xmp", "develop_xmp"]),
                pick_col(&["capture_time", "capture_date", "captureDate", "created"]),
                pick_col(&["rating"]),
                pick_col(&["flag", "pick"]),
                pick_col(&["color_label", "label", "colorLabels"]),
                pick_col(&["title"]),
                pick_col(&["description", "caption"]),
                pick_col(&["camera_make", "make"]),
                pick_col(&["camera_model", "model"]),
                pick_col(&["lens"]),
                pick_col(&["crs_json", "develop_settings", "develop"]),
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| CatalogError::Io(format!("query {tbl}: {e}")))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        (
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, Option<String>>(7)?,
                        ),
                        (
                            row.get::<_, Option<f64>>(8)?,
                            row.get::<_, Option<rusqlite::types::Value>>(9)?,
                            row.get::<_, Option<String>>(10)?,
                            row.get::<_, Option<String>>(11)?,
                            row.get::<_, Option<String>>(12)?,
                            row.get::<_, Option<String>>(13)?,
                            row.get::<_, Option<String>>(14)?,
                            row.get::<_, Option<String>>(15)?,
                            row.get::<_, Option<String>>(16)?,
                        ),
                    ))
                })
                .map_err(|e| CatalogError::Io(format!("read {tbl}: {e}")))?;

            for r in rows {
                let (
                    (
                        id_opt,
                        orig_name_opt,
                        orig_rel_opt,
                        smart_prev_opt,
                        std_prev_opt,
                        xmp_rel_opt,
                        inline_xmp_opt,
                        cap_time_opt,
                    ),
                    (
                        rating_f,
                        flag_val,
                        color_label_opt,
                        title_opt,
                        desc_opt,
                        make_opt,
                        model_opt,
                        lens_opt,
                        crs_raw_opt,
                    ),
                ) = r.map_err(|e| CatalogError::Io(format!("row {tbl}: {e}")))?;
                let Some(id) = non_empty_opt(id_opt) else {
                    continue;
                };
                let original_filename = non_empty_opt(orig_name_opt);
                let original_rel_path = non_empty_opt(orig_rel_opt);
                let smart_prev = non_empty_opt(smart_prev_opt);
                let std_prev = non_empty_opt(std_prev_opt);
                let preview_rel_path = smart_prev.clone().or(std_prev);
                let preview_is_smart = smart_prev.is_some()
                    || preview_rel_path
                        .as_deref()
                        .is_some_and(|p| p.to_ascii_lowercase().ends_with(".dng"));
                let xmp_rel_path = non_empty_opt(xmp_rel_opt);
                let inline_xmp = non_empty_opt(inline_xmp_opt);
                let capture_time = non_empty_opt(cap_time_opt);
                let color_label = non_empty_opt(color_label_opt);
                let title = non_empty_opt(title_opt);
                let description = non_empty_opt(desc_opt);
                let camera_make = non_empty_opt(make_opt);
                let camera_model = non_empty_opt(model_opt);
                let lens = non_empty_opt(lens_opt);
                let crs_raw_json = non_empty_opt(crs_raw_opt);
                let flag = flag_val.and_then(|v| match v {
                    rusqlite::types::Value::Integer(n) => match n {
                        1 => Some(Flag::Pick),
                        -1 => Some(Flag::Reject),
                        _ => Some(Flag::None),
                    },
                    rusqlite::types::Value::Real(f) => match f.round() as i64 {
                        1 => Some(Flag::Pick),
                        -1 => Some(Flag::Reject),
                        _ => Some(Flag::None),
                    },
                    rusqlite::types::Value::Text(s) => parse_flag_value(&s),
                    _ => None,
                });
                let rating = rating_f
                    .map(|f| f.round() as i8)
                    .filter(|r| (-1..=5).contains(r));
                let mut crs_sliders = BTreeMap::new();
                if let Some(ref cj) = crs_raw_json
                    && let Ok(JsonValue::Object(obj)) = serde_json::from_str::<JsonValue>(cj)
                {
                    parse_crs_json_map(&obj, &mut crs_sliders);
                }
                assets_map.insert(
                    id.clone(),
                    LrCloudAssetRecord {
                        id,
                        original_filename,
                        original_rel_path,
                        preview_rel_path,
                        preview_is_smart,
                        xmp_rel_path,
                        inline_xmp,
                        capture_time,
                        rating,
                        flag,
                        color_label,
                        title,
                        description,
                        camera_make,
                        camera_model,
                        camera_serial: None,
                        lens,
                        xmp_document_id: None,
                        xmp_original_document_id: None,
                        keywords: Vec::new(),
                        crs_sliders,
                        crs_raw_json,
                    },
                );
            }
        }
    } else {
        report.warnings.push(
            "Lightroom Cloud SQLite database matched no recognized asset table; falling back to manifest/directory scan".to_owned(),
        );
    }

    let kw_table = ["asset_keywords", "asset_tags"]
        .into_iter()
        .find(|t| sqlite_table_exists(conn, t));
    if let Some(kt) = kw_table {
        let cols = sqlite_table_columns(conn, kt);
        if cols.contains("asset_id") && (cols.contains("keyword") || cols.contains("tag")) {
            let kw_col = if cols.contains("keyword") {
                "keyword"
            } else {
                "tag"
            };
            let sql = format!("SELECT asset_id, {kw_col} FROM \"{kt}\"");
            if let Ok(mut stmt) = conn.prepare(&sql)
                && let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
            {
                for (aid, kw) in rows.flatten() {
                    if let Some(rec) = assets_map.get_mut(&aid)
                        && !kw.trim().is_empty()
                    {
                        rec.keywords.push(kw.trim().to_owned());
                    }
                }
            }
        }
    }

    let album_table = ["albums", "collections", "OzAlbum"]
        .into_iter()
        .find(|t| sqlite_table_exists(conn, t));
    if let Some(at) = album_table {
        let cols = sqlite_table_columns(conn, at);
        let id_col = ["id", "uuid", "album_id"]
            .into_iter()
            .find(|c| cols.contains(*c))
            .unwrap_or("NULL");
        let name_col = ["name", "title"]
            .into_iter()
            .find(|c| cols.contains(*c))
            .unwrap_or("NULL");
        let parent_col = ["parent_id", "parent"]
            .into_iter()
            .find(|c| cols.contains(*c))
            .unwrap_or("NULL");
        let folder_col = if cols.contains("is_folder") {
            "is_folder"
        } else {
            "0"
        };
        if id_col != "NULL" && name_col != "NULL" {
            let sql =
                format!("SELECT {id_col}, {name_col}, {parent_col}, {folder_col} FROM \"{at}\"");
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| CatalogError::Io(format!("query {at}: {e}")))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                })
                .map_err(|e| CatalogError::Io(format!("read {at}: {e}")))?;
            let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
            for r in rows {
                let (id_opt, name_opt, parent_id, is_f) =
                    r.map_err(|e| CatalogError::Io(format!("row {at}: {e}")))?;
                if let (Some(id), Some(name)) = (
                    id_opt.filter(|s| !s.trim().is_empty()),
                    name_opt.filter(|s| !s.trim().is_empty()),
                ) {
                    by_id.insert(id.clone(), albums.len());
                    albums.push(LrCloudAlbumRecord {
                        id,
                        name,
                        parent_id,
                        is_folder: is_f.unwrap_or(0) != 0,
                        asset_ids: Vec::new(),
                    });
                }
            }

            let item_table = [
                "album_assets",
                "album_items",
                "collection_assets",
                "OzAlbumAsset",
            ]
            .into_iter()
            .find(|t| sqlite_table_exists(conn, t));
            if let Some(it) = item_table {
                let icols = sqlite_table_columns(conn, it);
                let acol = ["album_id", "collection_id", "album"]
                    .into_iter()
                    .find(|c| icols.contains(*c));
                let scol = ["asset_id", "media_id", "asset"]
                    .into_iter()
                    .find(|c| icols.contains(*c));
                if let (Some(ac), Some(sc)) = (acol, scol) {
                    let order_col = ["order_index", "position", "sort_order"]
                        .into_iter()
                        .find(|c| icols.contains(*c))
                        .unwrap_or("rowid");
                    let isql = format!("SELECT {ac}, {sc} FROM \"{it}\" ORDER BY {order_col} ASC");
                    if let Ok(mut istmt) = conn.prepare(&isql)
                        && let Ok(irows) = istmt.query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })
                    {
                        for (al_id, as_id) in irows.flatten() {
                            if let Some(&idx) = by_id.get(&al_id) {
                                albums[idx].asset_ids.push(as_id);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

fn scan_lrlibrary_dir_entries(
    content_root: &Path,
    subdir_names: &[&str],
) -> Result<Vec<(String, RelPath)>> {
    let mut entries = Vec::new();
    let Ok(rd) = fs::read_dir(content_root) else {
        return Ok(entries);
    };
    let mut matched_dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| subdir_names.iter().any(|cand| n.eq_ignore_ascii_case(cand)))
        })
        .collect();
    matched_dirs.sort();
    for dir in matched_dirs {
        ensure_path_inside_root(content_root, &dir)?;
        for entry in WalkDir::new(&dir).follow_links(false) {
            let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let p = entry.path();
            let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !is_media_extension(ext) {
                continue;
            }
            ensure_path_inside_root(content_root, p)?;
            let rel_os = p
                .strip_prefix(content_root)
                .map_err(|e| CatalogError::Io(e.to_string()))?;
            let rel = sanitize_rel_path(&rel_os.to_string_lossy())?;
            let stem_low = p
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            entries.push((stem_low, rel));
        }
    }
    entries.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(entries)
}

fn index_scanned_by_stem(entries: &[(String, RelPath)]) -> BTreeMap<String, Vec<RelPath>> {
    let mut map: BTreeMap<String, Vec<RelPath>> = BTreeMap::new();
    for (stem, rel) in entries {
        if !stem.is_empty() {
            map.entry(stem.clone()).or_default().push(rel.clone());
        }
    }
    map
}

fn resolve_safe_lrlibrary_path(
    content_root: &Path,
    raw_rel: &str,
) -> Result<Option<(RelPath, PathBuf)>> {
    let rel = sanitize_rel_path(raw_rel)?;
    let cand = content_root.join(rel.as_str());
    if cand.exists() {
        ensure_path_inside_root(content_root, &cand)?;
        if cand.is_file() {
            return Ok(Some((rel, cand)));
        }
    }
    Ok(None)
}

fn import_lrlibrary_dir(
    pkg_dir: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let pkg_locks = crate::common::detect_package_locks(pkg_dir);
    ensure_package_unlocked(pkg_dir, opts.ignore_locks, report)?;
    let content_root =
        find_lrlibrary_content_root(pkg_dir).unwrap_or_else(|| pkg_dir.to_path_buf());
    ensure_path_inside_root(pkg_dir, &content_root)?;
    let root_uri = dir_endpoint_uri(&content_root)?;

    let mut assets_map: BTreeMap<String, LrCloudAssetRecord> = BTreeMap::new();
    let mut albums: Vec<LrCloudAlbumRecord> = Vec::new();

    if let Some(db_path) = find_lrlibrary_sqlite_in_root(&content_root) {
        ensure_path_inside_root(&content_root, &db_path)?;
        let snapshot_dir = if !pkg_locks.is_empty()
            && opts.ignore_locks
            && detect_sqlite_locks(&db_path).is_empty()
        {
            let tmp = tempfile::tempdir()
                .map_err(|e| CatalogError::Io(format!("create sqlite snapshot dir: {e}")))?;
            let snap_db = tmp.path().join(
                db_path
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("catalog.mcat")),
            );
            fs::copy(&db_path, &snap_db)?;
            for suffix in ["-wal", "-shm", "-journal"] {
                let side = PathBuf::from(format!("{}{suffix}", db_path.display()));
                if side.is_file() {
                    ensure_path_inside_root(&content_root, &side)?;
                    let dst = PathBuf::from(format!("{}{suffix}", snap_db.display()));
                    let _ = fs::copy(&side, &dst);
                }
            }
            Some((tmp, snap_db))
        } else {
            None
        };
        let open_target = snapshot_dir
            .as_ref()
            .map_or(db_path.as_path(), |(_, p)| p.as_path());
        let (conn, _guard) = open_sqlite_readonly(open_target, opts.ignore_locks, report)?;
        load_lrlibrary_from_sqlite(&conn, &mut assets_map, &mut albums, report)?;
    }

    if let Some(manifest_path) = find_lrlibrary_manifest_in_root(&content_root) {
        ensure_path_inside_root(&content_root, &manifest_path)?;
        load_lrlibrary_from_manifest(&manifest_path, &mut assets_map, &mut albums)?;
    }

    for meta_dir_name in ["metadata", "assets"] {
        let meta_dir = content_root.join(meta_dir_name);
        if meta_dir.is_dir() {
            ensure_path_inside_root(&content_root, &meta_dir)?;
            let mut json_files = Vec::new();
            for entry in WalkDir::new(&meta_dir).follow_links(false) {
                let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
                if entry.file_type().is_file()
                    && entry
                        .path()
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                {
                    json_files.push(entry.path().to_path_buf());
                }
            }
            json_files.sort();
            for jp in json_files {
                ensure_path_inside_root(&content_root, &jp)?;
                let raw = read_limited_string(&jp, "lrlibrary asset json", 16 * 1024 * 1024)?;
                if let Ok(val) = serde_json::from_str::<JsonValue>(&raw)
                    && let Some(rec) = parse_lrlibrary_asset_json(&val)
                {
                    assets_map.entry(rec.id.clone()).or_insert(rec);
                }
            }
        }
    }

    let scanned_originals_list = scan_lrlibrary_dir_entries(&content_root, &["originals"])?;
    let scanned_smart_list =
        scan_lrlibrary_dir_entries(&content_root, &["smart_previews", "Smart Previews"])?;
    let scanned_previews_list =
        scan_lrlibrary_dir_entries(&content_root, &["previews", "proxies"])?;
    let scanned_originals = index_scanned_by_stem(&scanned_originals_list);
    let scanned_smart = index_scanned_by_stem(&scanned_smart_list);
    let scanned_previews = index_scanned_by_stem(&scanned_previews_list);

    if assets_map.is_empty() {
        let mut matched_orig_stems = BTreeSet::new();
        for (stem, orig_rel) in &scanned_originals_list {
            let unique_stem = scanned_originals.get(stem).is_some_and(|v| v.len() == 1);
            let rec_id = if unique_stem && !stem.is_empty() {
                stem.clone()
            } else {
                orig_rel.to_string()
            };
            let smart = if unique_stem {
                scanned_smart
                    .get(stem)
                    .and_then(|v| (v.len() == 1).then(|| v[0].to_string()))
            } else {
                None
            };
            let prev = smart.clone().or_else(|| {
                if unique_stem {
                    scanned_previews
                        .get(stem)
                        .and_then(|v| (v.len() == 1).then(|| v[0].to_string()))
                } else {
                    None
                }
            });
            let preview_is_smart = smart.is_some()
                || prev
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().ends_with(".dng"));
            if !stem.is_empty() {
                matched_orig_stems.insert(stem.clone());
            }
            assets_map.insert(
                rec_id.clone(),
                LrCloudAssetRecord {
                    id: rec_id,
                    original_filename: Some(orig_rel.file_name().to_owned()),
                    original_rel_path: Some(orig_rel.to_string()),
                    preview_rel_path: prev,
                    preview_is_smart,
                    ..LrCloudAssetRecord::default()
                },
            );
        }
        let mut matched_smart_stems = BTreeSet::new();
        for (stem, smart_rel) in &scanned_smart_list {
            if matched_orig_stems.contains(stem)
                && scanned_originals.get(stem).is_some_and(|v| v.len() == 1)
                && scanned_smart.get(stem).is_some_and(|v| v.len() == 1)
            {
                continue;
            }
            let unique_stem = scanned_smart.get(stem).is_some_and(|v| v.len() == 1);
            let rec_id = if unique_stem && !stem.is_empty() {
                stem.clone()
            } else {
                smart_rel.to_string()
            };
            if !stem.is_empty() {
                matched_smart_stems.insert(stem.clone());
            }
            assets_map.insert(
                rec_id.clone(),
                LrCloudAssetRecord {
                    id: rec_id,
                    original_filename: None,
                    original_rel_path: None,
                    preview_rel_path: Some(smart_rel.to_string()),
                    preview_is_smart: true,
                    ..LrCloudAssetRecord::default()
                },
            );
        }
        for (stem, prev_rel) in &scanned_previews_list {
            if (matched_orig_stems.contains(stem)
                && scanned_originals.get(stem).is_some_and(|v| v.len() == 1)
                && scanned_previews.get(stem).is_some_and(|v| v.len() == 1))
                || (matched_smart_stems.contains(stem)
                    && scanned_smart.get(stem).is_some_and(|v| v.len() == 1))
            {
                continue;
            }
            let unique_stem = scanned_previews.get(stem).is_some_and(|v| v.len() == 1);
            let rec_id = if unique_stem && !stem.is_empty() {
                stem.clone()
            } else {
                prev_rel.to_string()
            };
            let is_smart = prev_rel.as_str().to_ascii_lowercase().ends_with(".dng");
            assets_map.insert(
                rec_id.clone(),
                LrCloudAssetRecord {
                    id: rec_id,
                    original_filename: None,
                    original_rel_path: None,
                    preview_rel_path: Some(prev_rel.to_string()),
                    preview_is_smart: is_smart,
                    ..LrCloudAssetRecord::default()
                },
            );
        }
    }

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    let mut cloud_id_to_asset: BTreeMap<String, AssetId> = BTreeMap::new();

    for rec in assets_map.values() {
        let id_low = rec.id.trim().to_ascii_lowercase();
        let resolved_orig = if let Some(ref raw_orig) = rec.original_rel_path {
            resolve_safe_lrlibrary_path(&content_root, raw_orig)?
        } else if let Some(rels) = scanned_originals.get(&id_low)
            && rels.len() == 1
        {
            let rel = &rels[0];
            let p = content_root.join(rel.as_str());
            if p.is_file() {
                ensure_path_inside_root(&content_root, &p)?;
                Some((rel.clone(), p))
            } else {
                None
            }
        } else {
            None
        };

        let mut inferred_preview_is_smart = rec.preview_is_smart;
        let resolved_preview = if let Some(ref raw_prev) = rec.preview_rel_path {
            resolve_safe_lrlibrary_path(&content_root, raw_prev)?
        } else if let Some(rels) = scanned_smart.get(&id_low)
            && rels.len() == 1
        {
            let rel = &rels[0];
            let p = content_root.join(rel.as_str());
            if p.is_file() {
                ensure_path_inside_root(&content_root, &p)?;
                inferred_preview_is_smart = true;
                Some((rel.clone(), p))
            } else {
                None
            }
        } else if let Some(rels) = scanned_previews.get(&id_low)
            && rels.len() == 1
        {
            let rel = &rels[0];
            let p = content_root.join(rel.as_str());
            if p.is_file() {
                ensure_path_inside_root(&content_root, &p)?;
                inferred_preview_is_smart = rel.as_str().to_ascii_lowercase().ends_with(".dng");
                Some((rel.clone(), p))
            } else {
                None
            }
        } else {
            None
        };

        // Parse optional XMP sidecar (inline, explicit path, or colocated beside original/preview).
        let mut xmp_sidecar = if let Some(ref xml) = rec.inline_xmp {
            Some(XmpSidecar::parse(xml)?)
        } else if let Some(ref raw_xmp) = rec.xmp_rel_path {
            if let Some((_, xp)) = resolve_safe_lrlibrary_path(&content_root, raw_xmp)? {
                let xml = read_limited_string(&xp, "XMP", DEFAULT_MAX_XMP_BYTES)?;
                Some(XmpSidecar::parse(&xml)?)
            } else {
                None
            }
        } else {
            None
        };

        let mut sidecar_rel_for_orig = None;
        if xmp_sidecar.is_none()
            && let Some((ref orig_rel, ref orig_disk)) = resolved_orig
            && let Some(parent_dir) = orig_disk.parent()
            && let Some((srel, sc)) =
                load_best_sidecar_for_asset(parent_dir, orig_rel, None, &opts.policy, report)?
        {
            sidecar_rel_for_orig = Some(srel);
            xmp_sidecar = Some(sc);
        }

        let (asset_id, is_surrogate, orig_len, orig_fmt, mut orig_fp) = match resolved_orig {
            Some((ref orig_rel, ref orig_disk)) => {
                let (id, len, fp, fmt) = match probe_media_file(orig_disk, Some(&content_root)) {
                    Ok(probed) => (
                        probed.asset_id,
                        probed.byte_len,
                        probed.fingerprint,
                        probed.format,
                    ),
                    Err(_) => {
                        let (id, len) = hash_file_blake3(orig_disk)?;
                        let (_, ext) = orig_rel.stem_and_ext();
                        let fmt = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
                        (id, len, CaptureFingerprint::default(), fmt)
                    }
                };
                (id, false, Some(len), fmt, fp)
            }
            None => {
                let surr_id = offline_surrogate_id("lrlibrary", &rec.id);
                let fmt = rec
                    .original_filename
                    .as_deref()
                    .or(rec.original_rel_path.as_deref())
                    .and_then(|s| Path::new(s).extension().and_then(|e| e.to_str()))
                    .map(str::to_ascii_uppercase);
                (surr_id, true, None, fmt, CaptureFingerprint::default())
            }
        };

        cloud_id_to_asset.insert(rec.id.clone(), asset_id);

        let mut preview_fp = CaptureFingerprint::default();
        let mut preview_embedded_xmp = None;
        let preview_binding = if let Some((ref prev_rel, ref prev_disk)) = resolved_preview {
            let meta = fs::metadata(prev_disk)?;
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_nanos()).ok());
            if let Ok(probed) = probe_media_file(prev_disk, Some(&content_root)) {
                preview_fp = probed.fingerprint;
                preview_fp.original_filename = None;
            }
            let skip_jpeg = preview_fp.dhash_64.is_some() && preview_fp.phash_64.is_some();
            let emb = extract_embedded_jpeg_hashes_and_xmp(prev_disk, skip_jpeg);
            if preview_fp.pixel_width.is_none() {
                preview_fp.pixel_width = emb.width;
            }
            if preview_fp.pixel_height.is_none() {
                preview_fp.pixel_height = emb.height;
            }
            if preview_fp.dhash_64.is_none() {
                preview_fp.dhash_64 = emb.dhash_64;
            }
            if preview_fp.phash_64.is_none() {
                preview_fp.phash_64 = emb.phash_64;
            }
            if let Some(ref ex) = emb.embedded_xmp {
                enrich_fingerprint_from_xmp(&mut preview_fp, ex);
            }
            preview_embedded_xmp = emb.embedded_xmp;
            let role = if inferred_preview_is_smart
                || prev_rel.as_str().to_ascii_lowercase().ends_with(".dng")
            {
                LocationRole::SmartPreview
            } else {
                LocationRole::PreviewCache
            };
            let allowed = match role {
                LocationRole::SmartPreview => opts.previews.include_smart(),
                LocationRole::PreviewCache => opts.previews.include_standard(),
                _ => true,
            };
            if allowed {
                Some(LocationBinding {
                    endpoint_uri: root_uri.clone(),
                    rel_path: prev_rel.clone(),
                    role,
                    present: true,
                    byte_len: Some(meta.len()),
                    mtime_ns,
                    sidecar_path: None,
                    sidecar_blake3: None,
                })
            } else {
                None
            }
        } else {
            None
        };

        let mut merged_sidecar = xmp_sidecar.or(preview_embedded_xmp).unwrap_or_default();
        if let Some(r) = rec.rating
            && let Ok(rat) = Rating::new(r)
        {
            merged_sidecar.metadata.rating = rat;
        }
        if let Some(fl) = rec.flag {
            merged_sidecar.metadata.flag = fl;
        }
        if let Some(ref lbl) = rec.color_label
            && !lbl.trim().is_empty()
        {
            merged_sidecar.metadata.color_label = normalize_color_label_for_policy(
                lbl,
                opts.policy.color_labels,
                false,
                report,
                Some(asset_id),
                "lrlibrary.color_label",
            )?;
        }
        if merged_sidecar.metadata.title.is_none() {
            merged_sidecar.metadata.title.clone_from(&rec.title);
        }
        if merged_sidecar.metadata.description.is_none() {
            merged_sidecar
                .metadata
                .description
                .clone_from(&rec.description);
        }
        if merged_sidecar.metadata.capture_time.is_none() {
            merged_sidecar
                .metadata
                .capture_time
                .clone_from(&rec.capture_time);
        }
        if merged_sidecar.metadata.camera_make.is_none() {
            merged_sidecar
                .metadata
                .camera_make
                .clone_from(&rec.camera_make);
        }
        if merged_sidecar.metadata.camera_model.is_none() {
            merged_sidecar
                .metadata
                .camera_model
                .clone_from(&rec.camera_model);
        }
        if merged_sidecar.metadata.lens.is_none() {
            merged_sidecar.metadata.lens.clone_from(&rec.lens);
        }
        for kw in &rec.keywords {
            if let Ok(tp) = TagPath::parse(kw) {
                merged_sidecar.metadata.tags.insert(tp);
            }
        }

        let orig_location = if let Some((orig_rel, _)) = resolved_orig {
            Some(LocationBinding {
                endpoint_uri: root_uri.clone(),
                rel_path: orig_rel,
                role: LocationRole::Original,
                present: true,
                byte_len: orig_len,
                mtime_ns: None,
                sidecar_path: sidecar_rel_for_orig,
                sidecar_blake3: None,
            })
        } else if let Some(ref raw_orig) = rec.original_rel_path {
            let rel = sanitize_rel_path(raw_orig)?;
            Some(LocationBinding {
                endpoint_uri: root_uri.clone(),
                rel_path: rel,
                role: LocationRole::Original,
                present: false,
                byte_len: None,
                mtime_ns: None,
                sidecar_path: None,
                sidecar_blake3: None,
            })
        } else if let Some(ref fname) = rec.original_filename {
            let rel = sanitize_rel_path(fname)?;
            Some(LocationBinding {
                endpoint_uri: root_uri.clone(),
                rel_path: rel,
                role: LocationRole::Original,
                present: false,
                byte_len: None,
                mtime_ns: None,
                sidecar_path: None,
                sidecar_blake3: None,
            })
        } else {
            None
        };

        let primary_location = orig_location.or_else(|| preview_binding.clone());
        let extra_preview = if primary_location
            .as_ref()
            .is_some_and(|l| l.role.is_original_tier())
        {
            preview_binding
        } else {
            None
        };

        let is_new = !state.assets.contains_key(&AssetKey(asset_id));
        apply_sidecar_to_state(
            &mut state,
            &mut clock,
            now_ms,
            ImportedAssetInfo {
                asset_id,
                byte_len: orig_len,
                format: orig_fmt,
                pair_key: None,
                location: primary_location,
            },
            &merged_sidecar,
        )?;
        if is_surrogate {
            mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "mudroom:Blake3".to_owned(),
                asset_id: Some(asset_id),
                path: rec.original_rel_path.clone().or_else(|| rec.original_filename.clone()),
                message: "Lightroom Cloud .lrlibrary original offline; created preview-backed surrogate awaiting original ingest".to_owned(),
            });
        }
        if let Some(prev_loc) = extra_preview {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertLocation {
                    asset_id,
                    binding: prev_loc,
                },
            )?;
            state.apply_event(&ev)?;
        }

        if let Some(ref fname) = rec.original_filename
            && !fname.trim().is_empty()
        {
            orig_fp.original_filename = Some(fname.trim().to_owned());
        } else if orig_fp.original_filename.is_none() {
            orig_fp.original_filename = rec
                .original_rel_path
                .as_deref()
                .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
                .map(ToOwned::to_owned);
        }
        if orig_fp.external_id.is_none() {
            orig_fp.external_id = Some(rec.id.clone());
        }
        if orig_fp.xmp_document_id.is_none() {
            orig_fp.xmp_document_id.clone_from(&rec.xmp_document_id);
        }
        if orig_fp.xmp_original_document_id.is_none() {
            orig_fp
                .xmp_original_document_id
                .clone_from(&rec.xmp_original_document_id);
        }
        if orig_fp.camera_make.is_none() {
            orig_fp
                .camera_make
                .clone_from(&merged_sidecar.metadata.camera_make);
        }
        if orig_fp.camera_model.is_none() {
            orig_fp
                .camera_model
                .clone_from(&merged_sidecar.metadata.camera_model);
        }
        if orig_fp.camera_serial.is_none() {
            orig_fp.camera_serial.clone_from(&rec.camera_serial);
        }
        if orig_fp.capture_time_utc.is_none()
            && let Some(ref ct) = merged_sidecar.metadata.capture_time
        {
            orig_fp.set_capture_time_str(ct);
        }
        enrich_fingerprint_from_xmp(&mut orig_fp, &merged_sidecar);
        orig_fp.merge_missing(&preview_fp);
        orig_fp.sanitize();
        if !orig_fp.is_empty() {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetCaptureFingerprint {
                    asset_id,
                    fingerprint: orig_fp,
                },
            )?;
            state.apply_event(&ev)?;
        }

        // Apply `crs:` edits from XMP sidecar and/or `.lrlibrary` develop JSON.
        let mut edit_delta = merged_sidecar.edit_delta.clone().unwrap_or_default();
        let mut crs_passthrough = extract_crs_passthrough(&merged_sidecar)?;
        if opts.policy.parametric_edits
            == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough
        {
            let mut mapped_crs = false;
            if let Some(parsed_crs) = parse_crs_from_sidecar(&merged_sidecar)? {
                merge_edit_delta_if_unset_common(&mut edit_delta, &parsed_crs);
                mapped_crs = true;
            }
            if let Some(parsed_json) = edit_delta_from_crs_sliders(&rec.crs_sliders)? {
                merge_edit_delta_if_unset_common(&mut edit_delta, &parsed_json);
                mapped_crs = true;
            }
            if mapped_crs {
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Approximate,
                    field: "crs:*".to_owned(),
                    asset_id: Some(asset_id),
                    path: rec
                        .original_rel_path
                        .clone()
                        .or_else(|| rec.preview_rel_path.clone()),
                    message: "mapped Lightroom Cloud crs: sliders to approximate EditDelta"
                        .to_owned(),
                });
            }
        }
        if !edit_delta.is_empty() || !crs_passthrough.is_empty() || rec.crs_raw_json.is_some() {
            let mut variant = state
                .get_asset(asset_id)
                .and_then(|a| a.variants.get(&VariantId::master()).cloned())
                .unwrap_or_else(Variant::master);
            variant.edit_delta = edit_delta;
            if !crs_passthrough.is_empty() {
                variant
                    .foreign_passthrough
                    .insert("crs".to_owned(), std::mem::take(&mut crs_passthrough));
            }
            if let Some(ref raw_json) = rec.crs_raw_json {
                variant
                    .foreign_passthrough
                    .insert("lrlibrary_develop".to_owned(), raw_json.clone());
            }
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertVariant {
                    asset_id,
                    variant,
                    base_revs: Vec::new(),
                },
            )?;
            state.apply_event(&ev)?;
        }

        report.assets_processed += 1;
        if is_new {
            report.assets_created += 1;
        } else {
            report.assets_updated += 1;
        }
    }

    // Import albums/folders.
    let valid_album_ids: BTreeSet<String> = albums.iter().map(|a| a.id.clone()).collect();
    for (idx, alb) in albums.iter().enumerate() {
        let cid = CollectionId::parse(&format!("lrlibrary-{}", sanitize_col_slug(&alb.id)))?;
        let parent_id = alb
            .parent_id
            .as_ref()
            .filter(|pid| *pid != &alb.id && valid_album_ids.contains(*pid))
            .map(|pid| CollectionId::parse(&format!("lrlibrary-{}", sanitize_col_slug(pid))))
            .transpose()?
            .filter(|pcid| pcid != &cid);
        let role = if alb.is_folder {
            CollectionRole::Set
        } else {
            CollectionRole::Album
        };
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertCollection {
                id: cid.clone(),
                name: alb.name.clone(),
                parent_id,
                role,
                sort_order: idx as i64,
                smart_query: None,
            },
        )?;
        state.apply_event(&ev)?;
        report.collections_processed += 1;

        for (item_idx, aid_str) in alb.asset_ids.iter().enumerate() {
            if let Some(&asset_id) = cloud_id_to_asset.get(aid_str) {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::AddCollectionItem {
                        collection_id: cid.clone(),
                        item: VariantRef {
                            asset_id,
                            variant_id: VariantId::master(),
                        },
                        order_key: item_idx as f64,
                    },
                )?;
                state.apply_event(&ev)?;
            }
        }
    }

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn sanitize_col_slug(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(55)
        .collect();
    if cleaned.is_empty() {
        let h = blake3::hash(raw.as_bytes()).to_hex();
        h[..16].to_owned()
    } else if cleaned != raw {
        let h = blake3::hash(raw.as_bytes()).to_hex();
        format!("{cleaned}_{}", &h[..8])
    } else {
        cleaned
    }
}

// ---------------------------------------------------------------------------
// 3. Adobe Lightroom Downloader / Takeout Folder+XMP Trees
// ---------------------------------------------------------------------------

/// Returns `true` when `dir` matches Adobe Lightroom Downloader's split
/// `Originals/` + (`Settings/` | `XMP/` | `Previews/`) directory layout.
pub(crate) fn is_lightroom_downloader_split_tree(dir: &Path) -> bool {
    dir.is_dir()
        && has_child_dir_ci(dir, "originals")
        && (has_child_dir_ci(dir, "settings")
            || has_child_dir_ci(dir, "xmp")
            || has_child_dir_ci(dir, "previews"))
}

/// Returns `true` when `dir` looks like a Lightroom Downloader / Takeout export tree
/// (either split `Originals/` + `Settings/`/`XMP/` or containing `crs:` XMP sidecars).
pub(crate) fn is_lightroom_downloader_dir(dir: &Path) -> bool {
    if is_lightroom_downloader_split_tree(dir) {
        return true;
    }
    if !dir.is_dir() {
        return false;
    }
    let mut checked = 0usize;
    let mut visited = 0usize;
    for entry in WalkDir::new(dir).max_depth(4).follow_links(false) {
        visited += 1;
        if visited > 512 {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("xmp"))
        {
            checked += 1;
            if let Ok(xml) = read_limited_string(entry.path(), "XMP", 256 * 1024)
                && (xml.contains(NS_CRS) || xml.contains("crs:"))
            {
                return true;
            }
            if checked >= 8 {
                break;
            }
        }
    }
    false
}

fn strip_xmp_suffix_ci(s: &str) -> &str {
    match s.rsplit_once('.') {
        Some((prefix, ext)) if ext.eq_ignore_ascii_case("xmp") => prefix,
        _ => s,
    }
}

fn strip_downloader_split_prefix(rel: &RelPath) -> (String, bool, bool) {
    let s = rel.as_str();
    let lower = s.to_ascii_lowercase();
    for (prefix, is_xmp_dir, is_preview_dir) in [
        ("originals/", false, false),
        ("settings/", true, false),
        ("xmp/", true, false),
        ("previews/", false, true),
        ("smart previews/", false, true),
        ("smart_previews/", false, true),
    ] {
        if let Some(rest) = lower
            .strip_prefix(prefix)
            .and_then(|_| s.get(prefix.len()..))
            && !rest.is_empty()
        {
            return (rest.to_owned(), is_xmp_dir, is_preview_dir);
        }
    }
    (s.to_owned(), false, false)
}

fn logical_stem_key(logical_rel: &str) -> String {
    let p = Path::new(logical_rel);
    let parent = p
        .parent()
        .and_then(|d| d.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if parent.is_empty() {
        stem
    } else {
        format!("{parent}/{stem}")
    }
}

fn logical_xmp_target_stem_key(logical_xmp_rel: &str) -> (Option<String>, String) {
    // Handles both `<file>.<ext>.xmp` (exact filename target) and `<stem>.xmp` (stem target).
    let no_xmp = strip_xmp_suffix_ci(logical_xmp_rel);
    let p = Path::new(no_xmp);
    let has_media_ext = p
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_media_extension);
    if has_media_ext {
        let parent = p
            .parent()
            .and_then(|d| d.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let fname = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let exact = if parent.is_empty() {
            fname
        } else {
            format!("{parent}/{fname}")
        };
        (Some(exact), logical_stem_key(no_xmp))
    } else {
        (None, no_xmp.to_ascii_lowercase())
    }
}

fn downloader_folder_collection_id(folder_path: &str) -> Result<CollectionId> {
    let h = blake3::hash(folder_path.as_bytes()).to_hex();
    CollectionId::parse(&format!("lr-dl-{}", &h[..16]))
}

/// Imports an Adobe Lightroom Downloader or "Originals + Settings/XMP" Takeout folder tree
/// directly into `state`, matching/promoting/linking against any existing assets in `state`
/// and preserving folder-derived album hierarchy, `crs:` edits, and ratings.
pub fn import_lightroom_downloader_into_state(
    dir: &Path,
    state: &mut CatalogState,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    if !dir.is_dir() {
        return Err(CatalogError::NotFound(format!(
            "Lightroom Downloader directory '{}' does not exist",
            dir.display()
        )));
    }
    ensure_path_inside_root(dir, dir)?;
    let root_uri = dir_endpoint_uri(dir)?;
    let split_mode = is_lightroom_downloader_split_tree(dir);

    struct ScannedMedia {
        disk_path: PathBuf,
        rel_path: RelPath,
        logical_rel: String,
        is_preview_only: bool,
    }
    struct ScannedXmp {
        rel_path: RelPath,
        logical_rel: String,
        xml: String,
        sidecar: XmpSidecar,
    }

    let mut media_files = Vec::new();
    let mut xmp_files = Vec::new();
    let mut all_paths = Vec::new();
    for entry in WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() > 0 && e.file_type().is_dir() {
                let ext = e.path().extension().and_then(|s| s.to_str());
                if ext.is_some_and(|x| {
                    x.eq_ignore_ascii_case("lrlibrary") || x.eq_ignore_ascii_case("lrdata")
                }) {
                    return false;
                }
            }
            true
        })
    {
        let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
        if entry.file_type().is_file() {
            all_paths.push(entry.path().to_path_buf());
        }
    }
    all_paths.sort();

    for p in all_paths {
        ensure_path_inside_root(dir, &p)?;
        let rel_os = p
            .strip_prefix(dir)
            .map_err(|e| CatalogError::Io(e.to_string()))?;
        let rel_path = sanitize_rel_path(&rel_os.to_string_lossy())?;
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext.eq_ignore_ascii_case("xmp") {
            let xml = read_limited_string(&p, "XMP", DEFAULT_MAX_XMP_BYTES)?;
            let sidecar = XmpSidecar::parse(&xml)?;
            let (logical_rel, _, _) = if split_mode {
                strip_downloader_split_prefix(&rel_path)
            } else {
                (rel_path.to_string(), false, false)
            };
            xmp_files.push(ScannedXmp {
                rel_path,
                logical_rel,
                xml,
                sidecar,
            });
        } else if is_media_extension(ext) {
            let (logical_rel, _, is_preview_only) = if split_mode {
                strip_downloader_split_prefix(&rel_path)
            } else {
                (rel_path.to_string(), false, false)
            };
            media_files.push(ScannedMedia {
                disk_path: p,
                rel_path,
                logical_rel,
                is_preview_only,
            });
        }
    }

    // Index XMP sidecars by logical exact filename (`dir/file.ext`) and stem (`dir/stem`).
    // Never register `<file>.<ext>.xmp` into `xmp_by_stem` so it cannot cross-attach to a sibling extension.
    let mut xmp_by_exact: BTreeMap<String, usize> = BTreeMap::new();
    let mut xmp_by_stem: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, xf) in xmp_files.iter().enumerate() {
        let (exact_opt, stem_key) = logical_xmp_target_stem_key(&xf.logical_rel);
        if let Some(exact) = exact_opt {
            xmp_by_exact.entry(exact).or_insert(idx);
        } else {
            xmp_by_stem.entry(stem_key).or_default().push(idx);
        }
    }

    // Count media files per stem that lack an exact `<file>.<ext>.xmp` match so we know
    // whether a stem sidecar can be consumed on conflict when a file also has an exact XMP.
    let mut media_without_exact_by_stem: BTreeMap<String, usize> = BTreeMap::new();
    for mf in &media_files {
        let exact_key = mf.logical_rel.to_ascii_lowercase();
        if !xmp_by_exact.contains_key(&exact_key) {
            *media_without_exact_by_stem
                .entry(logical_stem_key(&mf.logical_rel))
                .or_insert(0) += 1;
        }
    }

    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    for wm in state.actor_watermarks.values() {
        clock.receive(now_ms, wm);
    }

    let mut matched_xmp_indices = BTreeSet::new();
    let mut album_items: BTreeMap<String, Vec<AssetId>> = BTreeMap::new();

    for mf in &media_files {
        let mut probed = probe_media_file(&mf.disk_path, Some(dir))?;
        let mut preview_embedded_xmp = None;
        if mf.is_preview_only {
            let skip_jpeg =
                probed.fingerprint.dhash_64.is_some() && probed.fingerprint.phash_64.is_some();
            let emb = extract_embedded_jpeg_hashes_and_xmp(&mf.disk_path, skip_jpeg);
            if probed.fingerprint.pixel_width.is_none() {
                probed.fingerprint.pixel_width = emb.width;
            }
            if probed.fingerprint.pixel_height.is_none() {
                probed.fingerprint.pixel_height = emb.height;
            }
            if probed.fingerprint.dhash_64.is_none() {
                probed.fingerprint.dhash_64 = emb.dhash_64;
            }
            if probed.fingerprint.phash_64.is_none() {
                probed.fingerprint.phash_64 = emb.phash_64;
            }
            if let Some(ref ex) = emb.embedded_xmp {
                enrich_fingerprint_from_xmp(&mut probed.fingerprint, ex);
            }
            preview_embedded_xmp = emb.embedded_xmp;
        }

        let exact_key = mf.logical_rel.to_ascii_lowercase();
        let stem_key = logical_stem_key(&mf.logical_rel);
        let exact_idx = xmp_by_exact.get(&exact_key).copied();
        let stem_idx = xmp_by_stem.get(&stem_key).and_then(|cands| {
            let compatible: Vec<usize> = cands
                .iter()
                .copied()
                .filter(|i| {
                    xmp_files[*i].sidecar.asset_id.is_none()
                        || xmp_files[*i].sidecar.asset_id == Some(probed.asset_id)
                })
                .collect();
            compatible
                .iter()
                .copied()
                .find(|i| xmp_files[*i].sidecar.asset_id == Some(probed.asset_id))
                .or_else(|| compatible.first().copied())
        });

        let chosen_idx: Option<usize> = match (exact_idx, stem_idx) {
            (Some(eidx), Some(sidx))
                if media_without_exact_by_stem
                    .get(&stem_key)
                    .copied()
                    .unwrap_or(0)
                    == 0 =>
            {
                matched_xmp_indices.insert(eidx);
                matched_xmp_indices.insert(sidx);
                let ex = &xmp_files[eidx];
                let sx = &xmp_files[sidx];
                let canon_stem = sidecar_rel_path(&mf.rel_path, SidecarNaming::Stem)?;
                let canon_full = sidecar_rel_path(&mf.rel_path, SidecarNaming::FileWithExt)?;
                let res = resolve_sidecars_for_asset(
                    &mf.rel_path,
                    (!mf.is_preview_only).then_some(probed.asset_id),
                    &[(canon_stem, sx.xml.as_str()), (canon_full, ex.xml.as_str())],
                )?;
                if let Some(conflict) = res.conflict {
                    match opts.policy.sidecar_conflict {
                        SidecarConflictPolicy::FailOnDivergence => {
                            report.conflicts.push(ConflictRecord {
                                target: mf.rel_path.to_string(),
                                asset_id: (!mf.is_preview_only).then_some(probed.asset_id),
                                fields: conflict.differing_fields,
                                message: format!(
                                    "divergent sidecars '{}' and '{}'",
                                    sx.rel_path, ex.rel_path
                                ),
                            });
                            Some(eidx)
                        }
                        SidecarConflictPolicy::PreferFileWithExt => {
                            report.warnings.push(format!(
                                "sidecars '{}' and '{}' diverged; preferred '{}'",
                                sx.rel_path, ex.rel_path, ex.rel_path
                            ));
                            Some(eidx)
                        }
                        SidecarConflictPolicy::PreferStem => {
                            report.warnings.push(format!(
                                "sidecars '{}' and '{}' diverged; preferred '{}'",
                                sx.rel_path, ex.rel_path, sx.rel_path
                            ));
                            Some(sidx)
                        }
                    }
                } else {
                    Some(eidx)
                }
            }
            (Some(eidx), _) => Some(eidx),
            (None, Some(sidx)) => Some(sidx),
            (None, None) => None,
        };

        let (sidecar, sidecar_rel, sidecar_blake3) = if let Some(cidx) = chosen_idx {
            matched_xmp_indices.insert(cidx);
            let xf = &xmp_files[cidx];
            (
                xf.sidecar.clone(),
                Some(xf.rel_path.clone()),
                Some(AssetId(blake3::hash(xf.xml.as_bytes()))),
            )
        } else {
            (preview_embedded_xmp.unwrap_or_default(), None, None)
        };

        let mut fp = probed.fingerprint.clone();
        enrich_fingerprint_from_xmp(&mut fp, &sidecar);
        fp.sanitize();

        let role = if mf.is_preview_only {
            if mf.rel_path.as_str().to_ascii_lowercase().ends_with(".dng") {
                LocationRole::SmartPreview
            } else {
                LocationRole::PreviewCache
            }
        } else {
            LocationRole::Original
        };
        let allowed = match role {
            LocationRole::SmartPreview => opts.previews.include_smart(),
            LocationRole::PreviewCache => opts.previews.include_standard(),
            _ => true,
        };
        if !allowed {
            continue;
        }

        let binding = LocationBinding {
            endpoint_uri: root_uri.clone(),
            rel_path: mf.rel_path.clone(),
            role,
            present: true,
            byte_len: Some(probed.byte_len),
            mtime_ns: probed.mtime_ns,
            sidecar_path: sidecar_rel,
            sidecar_blake3,
        };

        let incoming_id = if mf.is_preview_only {
            offline_surrogate_id("lr-downloader-preview", mf.rel_path.as_str())
        } else {
            probed.asset_id
        };

        let resolved_id =
            match match_fingerprint_against_state(state, incoming_id, &fp, MatchOptions::default())
            {
                MatchOutcome::ExactBlake3 { asset_id } => {
                    let existing = state.get_asset(asset_id);
                    let was_surrogate = existing.as_ref().is_some_and(|a| a.is_surrogate);
                    let existing_fp = existing.as_ref().map(|a| a.fingerprint.clone());
                    apply_sidecar_to_state(
                        state,
                        &mut clock,
                        now_ms,
                        ImportedAssetInfo {
                            asset_id,
                            byte_len: (!mf.is_preview_only).then_some(probed.byte_len),
                            format: (!mf.is_preview_only)
                                .then_some(probed.format.clone())
                                .flatten(),
                            pair_key: None,
                            location: Some(binding),
                        },
                        &sidecar,
                    )?;
                    if !mf.is_preview_only && was_surrogate {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetAssetSurrogate {
                                asset_id,
                                is_surrogate: false,
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    let fp_delta = if !mf.is_preview_only && was_surrogate {
                        fp
                    } else if let Some(ref ex) = existing_fp {
                        missing_fingerprint_fields(ex, &fp)
                    } else {
                        fp
                    };
                    if !fp_delta.is_empty() {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id,
                                fingerprint: fp_delta,
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    report.assets_processed += 1;
                    report.assets_updated += 1;
                    asset_id
                }
                MatchOutcome::AutoMatch { candidate } => {
                    let suppress_distinct_original_autolink = !mf.is_preview_only
                        && !candidate.is_surrogate
                        && !candidate.strong_id_match
                        && state
                            .get_asset(candidate.asset_id)
                            .is_some_and(|a| a.has_present_original());
                    if suppress_distinct_original_autolink {
                        apply_sidecar_to_state(
                            state,
                            &mut clock,
                            now_ms,
                            ImportedAssetInfo {
                                asset_id: incoming_id,
                                byte_len: Some(probed.byte_len),
                                format: probed.format.clone(),
                                pair_key: None,
                                location: Some(binding.clone()),
                            },
                            &sidecar,
                        )?;
                        if !fp.is_empty() {
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::SetCaptureFingerprint {
                                    asset_id: incoming_id,
                                    fingerprint: fp.clone(),
                                },
                            )?;
                            state.apply_event(&ev)?;
                        }
                        let sid = LinkSuggestion::deterministic_id(
                            LinkActionKind::AttachLocation,
                            candidate.asset_id,
                            incoming_id,
                            &binding,
                        );
                        if state.get_link_suggestion(&sid).is_none() {
                            let sugg = LinkSuggestion {
                                id: sid,
                                action: LinkActionKind::AttachLocation,
                                target_asset_id: candidate.asset_id,
                                incoming_asset_id: incoming_id,
                                incoming_location: binding,
                                incoming_fingerprint: fp,
                                confidence: candidate.confidence,
                                rationale: truncate_clean_text(&candidate.reasons.join("; "), 1024),
                                status: LinkSuggestionStatus::Pending,
                            };
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::ProposeLinkSuggestion { suggestion: sugg },
                            )?;
                            state.apply_event(&ev)?;
                        }
                        report.assets_processed += 1;
                        report.assets_created += 1;
                        incoming_id
                    } else if candidate.is_surrogate && !mf.is_preview_only {
                        let reason = truncate_clean_text(&candidate.reasons.join("; "), 512);
                        let promo = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::PromoteAsset {
                                from_id: candidate.asset_id,
                                to_id: probed.asset_id,
                                reason: (!reason.is_empty()).then_some(reason),
                            },
                        )?;
                        state.apply_event(&promo)?;
                        let uns = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetAssetSurrogate {
                                asset_id: probed.asset_id,
                                is_surrogate: false,
                            },
                        )?;
                        state.apply_event(&uns)?;
                        apply_sidecar_to_state(
                            state,
                            &mut clock,
                            now_ms,
                            ImportedAssetInfo {
                                asset_id: probed.asset_id,
                                byte_len: Some(probed.byte_len),
                                format: probed.format.clone(),
                                pair_key: None,
                                location: Some(binding),
                            },
                            &sidecar,
                        )?;
                        if !fp.is_empty() {
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::SetCaptureFingerprint {
                                    asset_id: probed.asset_id,
                                    fingerprint: fp,
                                },
                            )?;
                            state.apply_event(&ev)?;
                        }
                        report.assets_processed += 1;
                        report.assets_updated += 1;
                        probed.asset_id
                    } else {
                        let link_role = if role == LocationRole::Original {
                            LocationRole::BackupCopy
                        } else {
                            role
                        };
                        let linked_binding = LocationBinding {
                            role: link_role,
                            ..binding
                        };
                        let existing_fp = state
                            .get_asset(candidate.asset_id)
                            .map(|a| a.fingerprint.clone());
                        apply_sidecar_to_state(
                            state,
                            &mut clock,
                            now_ms,
                            ImportedAssetInfo {
                                asset_id: candidate.asset_id,
                                byte_len: None,
                                format: None,
                                pair_key: None,
                                location: Some(linked_binding),
                            },
                            &sidecar,
                        )?;
                        let fp_delta = match existing_fp {
                            Some(ref ex) => missing_fingerprint_fields(ex, &fp),
                            None => fp,
                        };
                        if !fp_delta.is_empty() {
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::SetCaptureFingerprint {
                                    asset_id: candidate.asset_id,
                                    fingerprint: fp_delta,
                                },
                            )?;
                            state.apply_event(&ev)?;
                        }
                        report.assets_processed += 1;
                        report.assets_updated += 1;
                        candidate.asset_id
                    }
                }
                MatchOutcome::Suggested { candidates } => {
                    apply_sidecar_to_state(
                        state,
                        &mut clock,
                        now_ms,
                        ImportedAssetInfo {
                            asset_id: incoming_id,
                            byte_len: (!mf.is_preview_only).then_some(probed.byte_len),
                            format: (!mf.is_preview_only)
                                .then_some(probed.format.clone())
                                .flatten(),
                            pair_key: None,
                            location: Some(binding.clone()),
                        },
                        &sidecar,
                    )?;
                    if mf.is_preview_only {
                        mark_asset_surrogate(state, &mut clock, now_ms, incoming_id)?;
                    }
                    if !fp.is_empty() {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: incoming_id,
                                fingerprint: fp.clone(),
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    for cand in candidates {
                        let action = if cand.is_surrogate && !mf.is_preview_only {
                            LinkActionKind::PromoteSurrogate
                        } else {
                            LinkActionKind::AttachLocation
                        };
                        let sid = LinkSuggestion::deterministic_id(
                            action,
                            cand.asset_id,
                            incoming_id,
                            &binding,
                        );
                        if state.get_link_suggestion(&sid).is_none() {
                            let sugg = LinkSuggestion {
                                id: sid,
                                action,
                                target_asset_id: cand.asset_id,
                                incoming_asset_id: incoming_id,
                                incoming_location: binding.clone(),
                                incoming_fingerprint: fp.clone(),
                                confidence: cand.confidence,
                                rationale: truncate_clean_text(&cand.reasons.join("; "), 1024),
                                status: LinkSuggestionStatus::Pending,
                            };
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::ProposeLinkSuggestion { suggestion: sugg },
                            )?;
                            state.apply_event(&ev)?;
                        }
                    }
                    report.assets_processed += 1;
                    report.assets_created += 1;
                    incoming_id
                }
                MatchOutcome::NoMatch => {
                    apply_sidecar_to_state(
                        state,
                        &mut clock,
                        now_ms,
                        ImportedAssetInfo {
                            asset_id: incoming_id,
                            byte_len: (!mf.is_preview_only).then_some(probed.byte_len),
                            format: (!mf.is_preview_only)
                                .then_some(probed.format.clone())
                                .flatten(),
                            pair_key: None,
                            location: Some(binding),
                        },
                        &sidecar,
                    )?;
                    if mf.is_preview_only {
                        mark_asset_surrogate(state, &mut clock, now_ms, incoming_id)?;
                    }
                    if !fp.is_empty() {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: incoming_id,
                                fingerprint: fp,
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    report.assets_processed += 1;
                    report.assets_created += 1;
                    incoming_id
                }
            };

        let crs_ctx = DownloaderCrsContext {
            asset_id: resolved_id,
            rel_str: mf.rel_path.as_str(),
            sidecar: &sidecar,
        };
        apply_crs_for_downloader_item(state, &mut clock, now_ms, crs_ctx, opts, report)?;

        if let Some(parent_dir) = Path::new(&mf.logical_rel)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
        {
            album_items
                .entry(parent_dir.to_owned())
                .or_default()
                .push(resolved_id);
        }
    }

    // Handle orphan XMP sidecars (no media file on disk -> offline surrogate ready for late linking).
    for (idx, xf) in xmp_files.iter().enumerate() {
        if matched_xmp_indices.contains(&idx) {
            continue;
        }
        let no_xmp = strip_xmp_suffix_ci(&xf.logical_rel);
        let media_rel = sanitize_rel_path(no_xmp)?;
        let (asset_id, is_surrogate) = match xf.sidecar.asset_id {
            Some(id) => (id, false),
            None => (
                offline_surrogate_id("lr-downloader-xmp", xf.rel_path.as_str()),
                true,
            ),
        };
        let mut fp = CaptureFingerprint {
            original_filename: Some(media_rel.file_name().to_owned()),
            camera_make: xf.sidecar.metadata.camera_make.clone(),
            camera_model: xf.sidecar.metadata.camera_model.clone(),
            ..CaptureFingerprint::default()
        };
        if let Some(ref ct) = xf.sidecar.metadata.capture_time {
            fp.set_capture_time_str(ct);
        }
        enrich_fingerprint_from_xmp(&mut fp, &xf.sidecar);
        fp.sanitize();

        let binding = LocationBinding {
            endpoint_uri: root_uri.clone(),
            rel_path: media_rel,
            role: LocationRole::Original,
            present: false,
            byte_len: None,
            mtime_ns: None,
            sidecar_path: Some(xf.rel_path.clone()),
            sidecar_blake3: Some(AssetId(blake3::hash(xf.xml.as_bytes()))),
        };
        let resolved_id =
            match match_fingerprint_against_state(state, asset_id, &fp, MatchOptions::default()) {
                MatchOutcome::ExactBlake3 { asset_id: existing }
                | MatchOutcome::AutoMatch {
                    candidate:
                        crate::matching::MatchCandidate {
                            asset_id: existing, ..
                        },
                } => {
                    let has_present = state
                        .get_asset(existing)
                        .is_some_and(|a| a.has_present_original());
                    let existing_fp = state.get_asset(existing).map(|a| a.fingerprint.clone());
                    apply_sidecar_to_state(
                        state,
                        &mut clock,
                        now_ms,
                        ImportedAssetInfo {
                            asset_id: existing,
                            byte_len: None,
                            format: None,
                            pair_key: None,
                            location: (!has_present).then_some(binding),
                        },
                        &xf.sidecar,
                    )?;
                    let fp_delta = match existing_fp {
                        Some(ref ex) => missing_fingerprint_fields(ex, &fp),
                        None => fp,
                    };
                    if !fp_delta.is_empty() {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id: existing,
                                fingerprint: fp_delta,
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    report.assets_processed += 1;
                    report.assets_updated += 1;
                    existing
                }
                MatchOutcome::Suggested { candidates } => {
                    apply_sidecar_to_state(
                        state,
                        &mut clock,
                        now_ms,
                        ImportedAssetInfo {
                            asset_id,
                            byte_len: None,
                            format: None,
                            pair_key: None,
                            location: Some(binding.clone()),
                        },
                        &xf.sidecar,
                    )?;
                    if is_surrogate {
                        mark_asset_surrogate(state, &mut clock, now_ms, asset_id)?;
                    }
                    if !fp.is_empty() {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id,
                                fingerprint: fp.clone(),
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    for cand in candidates {
                        let sid = LinkSuggestion::deterministic_id(
                            LinkActionKind::AttachLocation,
                            cand.asset_id,
                            asset_id,
                            &binding,
                        );
                        if state.get_link_suggestion(&sid).is_none() {
                            let sugg = LinkSuggestion {
                                id: sid,
                                action: LinkActionKind::AttachLocation,
                                target_asset_id: cand.asset_id,
                                incoming_asset_id: asset_id,
                                incoming_location: binding.clone(),
                                incoming_fingerprint: fp.clone(),
                                confidence: cand.confidence,
                                rationale: truncate_clean_text(&cand.reasons.join("; "), 1024),
                                status: LinkSuggestionStatus::Pending,
                            };
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::ProposeLinkSuggestion { suggestion: sugg },
                            )?;
                            state.apply_event(&ev)?;
                        }
                    }
                    report.assets_processed += 1;
                    report.assets_created += 1;
                    asset_id
                }
                MatchOutcome::NoMatch => {
                    apply_sidecar_to_state(
                        state,
                        &mut clock,
                        now_ms,
                        ImportedAssetInfo {
                            asset_id,
                            byte_len: None,
                            format: None,
                            pair_key: None,
                            location: Some(binding),
                        },
                        &xf.sidecar,
                    )?;
                    if is_surrogate {
                        mark_asset_surrogate(state, &mut clock, now_ms, asset_id)?;
                    }
                    if !fp.is_empty() {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::SetCaptureFingerprint {
                                asset_id,
                                fingerprint: fp,
                            },
                        )?;
                        state.apply_event(&ev)?;
                    }
                    report.assets_processed += 1;
                    report.assets_created += 1;
                    asset_id
                }
            };

        let crs_ctx = DownloaderCrsContext {
            asset_id: resolved_id,
            rel_str: xf.rel_path.as_str(),
            sidecar: &xf.sidecar,
        };
        apply_crs_for_downloader_item(state, &mut clock, now_ms, crs_ctx, opts, report)?;

        if let Some(parent_dir) = Path::new(&xf.logical_rel)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
        {
            album_items
                .entry(parent_dir.to_owned())
                .or_default()
                .push(resolved_id);
        }
    }

    // Build folder-derived album hierarchy (`Set` for parent dirs, `Album` for asset-bearing dirs).
    let mut created_dirs = BTreeSet::new();
    let dir_keys: Vec<String> = album_items.keys().cloned().collect();
    for dir_path in &dir_keys {
        let segments: Vec<&str> = dir_path.split('/').filter(|s| !s.is_empty()).collect();
        let mut prefix = String::new();
        for (depth, seg) in segments.iter().enumerate() {
            let parent_cid = if prefix.is_empty() {
                None
            } else {
                Some(downloader_folder_collection_id(&prefix)?)
            };
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if created_dirs.insert(prefix.clone()) {
                let cid = downloader_folder_collection_id(&prefix)?;
                let has_direct_assets = album_items.contains_key(&prefix);
                let role = if has_direct_assets {
                    CollectionRole::Album
                } else {
                    CollectionRole::Set
                };
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::UpsertCollection {
                        id: cid,
                        name: (*seg).to_owned(),
                        parent_id: parent_cid,
                        role,
                        sort_order: depth as i64,
                        smart_query: None,
                    },
                )?;
                state.apply_event(&ev)?;
                report.collections_processed += 1;
            }
        }
    }
    for (dir_path, asset_ids) in album_items {
        let cid = downloader_folder_collection_id(&dir_path)?;
        for (idx, aid) in asset_ids.into_iter().enumerate() {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::AddCollectionItem {
                    collection_id: cid.clone(),
                    item: VariantRef {
                        asset_id: aid,
                        variant_id: VariantId::master(),
                    },
                    order_key: idx as f64,
                },
            )?;
            state.apply_event(&ev)?;
        }
    }

    Ok(())
}

struct DownloaderCrsContext<'a> {
    asset_id: AssetId,
    rel_str: &'a str,
    sidecar: &'a XmpSidecar,
}

fn apply_crs_for_downloader_item(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    ctx: DownloaderCrsContext<'_>,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let DownloaderCrsContext {
        asset_id,
        rel_str,
        sidecar,
    } = ctx;
    let crs_pass = extract_crs_passthrough(sidecar)?;
    let parsed_crs = if opts.policy.parametric_edits
        == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough
    {
        parse_crs_from_sidecar(sidecar)?
    } else {
        None
    };
    if parsed_crs.is_some() || !crs_pass.is_empty() {
        let mut variant = state
            .get_asset(asset_id)
            .and_then(|a| a.variants.get(&VariantId::master()).cloned())
            .unwrap_or_else(Variant::master);
        if let Some(ref crs) = parsed_crs {
            merge_edit_delta_if_unset_common(&mut variant.edit_delta, crs);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "crs:*".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_str.to_owned()),
                message: "mapped Lightroom crs: attributes to approximate EditDelta".to_owned(),
            });
        }
        if !crs_pass.is_empty() {
            variant
                .foreign_passthrough
                .insert("crs".to_owned(), crs_pass);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "crs:passthrough".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_str.to_owned()),
                message: "preserved Lightroom crs: attributes verbatim".to_owned(),
            });
        }
        let ev = make_event(
            clock,
            now_ms,
            CatalogOp::UpsertVariant {
                asset_id,
                variant,
                base_revs: Vec::new(),
            },
        )?;
        state.apply_event(&ev)?;
    }
    Ok(())
}
