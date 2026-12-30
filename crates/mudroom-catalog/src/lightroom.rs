use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use rusqlite::{Connection, params};

use crate::{
    adapter::{
        CatalogExporter, CatalogImporter, ConversionDirection, ConversionReport, ExportOptions,
        ExportTarget, FidelityTier, FieldDiagnostic, FolderCollectionPolicy, ImportOptions,
        ImportOutput, ImportSource, ParametricEditPolicy, VirtualCopyPolicy,
    },
    common::{
        ImportedAssetInfo, PASSTHROUGH_XMP_FOREIGN_KEY, XmpForeignEnvelope, apply_sidecar_to_state,
        asset_export_rel_path, dir_endpoint_uri, export_assets_to_xmp_dir,
        file_uri_to_local_string, hash_file_blake3, load_best_sidecar_for_asset, make_event,
        normalize_color_label_for_policy, now_unix_ms, offline_surrogate_id, open_sqlite_readonly,
        probe_xmp_paired_media, sanitize_rel_path, sqlite_table_columns, sqlite_table_exists,
        upsert_foreign_attr, write_sqlite_copy_verified,
    },
    crdt::{CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result},
    model::{
        Asset, AssetKey, CollectionId, CollectionRole, CropRect, CurvePoint, EditDelta, Flag,
        GpsCoords, LocationBinding, Orientation, PairKey, PairKind, Rating, SmartPredicate,
        TagPath, Variant, VariantId, VariantRef,
    },
    xmp::{DEFAULT_MAX_XMP_BYTES, XmpSidecar},
};

/// Adobe Camera Raw Settings XMP namespace (`crs:`).
pub const NS_CRS: &str = "http://ns.adobe.com/camera-raw-settings/1.0/";

/// Bidirectional adapter for **Adobe Lightroom Classic** (`.lrcat` SQLite + `<stem>.xmp` `crs:` sidecars).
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
                    "lightroom adapter import requires a local Path to a .lrcat file or directory",
                ));
            }
        };

        if !path.exists() {
            return Err(CatalogError::NotFound(format!(
                "Lightroom source '{}' does not exist",
                path.display()
            )));
        }

        // Directory without explicit `.lrcat` file: search for a single `.lrcat` or fall back to `<stem>.xmp` import.
        let lrcat_path = if path.is_dir() {
            find_lrcat_in_dir(path)?
        } else {
            Some(path.to_path_buf())
        };

        let Some(db_path) = lrcat_path else {
            let mut xmp_out = crate::adapter::XmpSidecarAdapter.import(source, opts)?;
            xmp_out.report.adapter_id = CatalogImporter::format_id(self).to_owned();
            parse_crs_into_state_from_dir(path, &mut xmp_out.state, opts, &mut xmp_out.report)?;
            return Ok(xmp_out);
        };

        let (conn, _snap_guard) = open_sqlite_readonly(&db_path, opts.ignore_locks, &mut report)?;
        import_lrcat_conn(&conn, &db_path, opts, &mut report)
    }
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

    let roots = load_root_folders(conn, catalog_dir)?;
    let folders = load_folders(conn)?;
    let files = load_files(conn)?;
    let images = load_images(conn)?;
    let exif_map = load_exif_map(conn)?;
    let xmp_blob_map = load_additional_xmp(conn)?;
    let keywords = load_keywords(conn)?;
    let image_keywords = load_image_keywords(conn)?;
    let stack_map = load_stacks(conn)?;

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    // Map `Adobe_images.id_local` -> `(AssetId, VariantId)` so collections can reference exact variants.
    let mut image_id_to_ref: BTreeMap<i64, VariantRef> = BTreeMap::new();

    // First resolve each `AgLibraryFile.id_local` -> `(AssetId, RelPath, disk_sidecar, EndpointUri, Option<u64>, Option<String>)`.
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
        let disk_path = root_disk.map(|d| d.join(rel_path.as_str()));

        let (present, byte_len, physical_id) = match disk_path.as_ref().filter(|p| p.is_file()) {
            Some(p) => {
                let (id, len) = hash_file_blake3(p)?;
                (true, Some(len), Some(id))
            }
            None => (false, None, None),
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
                        format!("{}:{}", file.id_global, rel_path)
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

        let mut merged_sidecar = if is_master {
            match (disk_sidecar, db_sidecar.as_ref()) {
                (Some((_, disk)), Some(db)) => {
                    // Disk sidecar takes precedence; preserve foreign namespaces/attrs/children/descriptions from DB.
                    let mut combined = disk.clone();
                    if let Some(env) = XmpForeignEnvelope::from_sidecar(db) {
                        env.apply_to_sidecar(&mut combined);
                    }
                    combined
                }
                (Some((_, disk)), None) => disk.clone(),
                (None, Some(db)) => db.clone(),
                (None, None) => XmpSidecar::default(),
            }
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
                role: crate::model::LocationRole::Original,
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
                crate::common::mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
            }
            let mut fp = mudroom_core::CaptureFingerprint {
                original_filename: Some(rf.rel_path.file_name().to_owned()),
                camera_make: merged_sidecar.metadata.camera_make.clone(),
                camera_model: merged_sidecar.metadata.camera_model.clone(),
                external_id: rf.external_id.clone(),
                ..mudroom_core::CaptureFingerprint::default()
            };
            if let Some(ref ct) = merged_sidecar.metadata.capture_time {
                fp.set_capture_time_str(ct);
            }
            crate::matching::enrich_fingerprint_from_xmp(&mut fp, &merged_sidecar);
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

        // Build/apply variant (master or virtual copy) + `crs:` parametric edit mapping.
        let mut edit_delta = merged_sidecar.edit_delta.clone().unwrap_or_default();
        let mut crs_passthrough = extract_crs_passthrough(&merged_sidecar)?;
        if opts.policy.parametric_edits
            == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough
            && let Some(parsed_crs) = parse_crs_from_sidecar(&merged_sidecar)?
        {
            merge_edit_delta_if_unset(&mut edit_delta, &parsed_crs);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "crs:*".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rf.rel_path.to_string()),
                message: "mapped Lightroom crs: global sliders/crop to approximate EditDelta"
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

        // Ensure variant is recorded if it's a virtual copy or has edits/passthrough/foreign XML.
        let foreign_env =
            XmpForeignEnvelope::from_sidecar(&merged_sidecar).filter(|e| !e.is_empty());
        if !is_master
            || !edit_delta.is_empty()
            || !crs_passthrough.is_empty()
            || foreign_env.is_some()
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
                CatalogOp::UpsertVariant { asset_id, variant },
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

    // Import Collections, Collection Sets, and Smart Collections.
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
        "SELECT id_local, rootFile, {}, {}, {}, {}, {}, {}, {}, {} FROM Adobe_images",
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
                master_image: row.get(2)?,
                copy_name: row.get(3)?,
                rating: row.get(4)?,
                pick: row.get(5)?,
                color_labels: row.get(6)?,
                file_format: row.get(7)?,
                orientation: row.get(8)?,
                capture_time: row.get(9)?,
            })
        })
        .map_err(|e| CatalogError::Io(format!("read Adobe_images: {e}")))?;
    for r in rows {
        let img = r.map_err(|e| CatalogError::Io(format!("row Adobe_images: {e}")))?;
        map.insert(img.id_local, img);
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

fn import_lr_collections(
    conn: &Connection,
    image_id_to_ref: &BTreeMap<i64, VariantRef>,
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    report: &mut ConversionReport,
) -> Result<()> {
    if !sqlite_table_exists(conn, "AgLibraryCollection") {
        return Ok(());
    }
    let cols = sqlite_table_columns(conn, "AgLibraryCollection");
    let sql = format!(
        "SELECT id_local, name, {}, {}, {} FROM AgLibraryCollection ORDER BY id_local ASC",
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
        .map_err(|e| CatalogError::Io(format!("query AgLibraryCollection: {e}")))?;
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
        .map_err(|e| CatalogError::Io(format!("read AgLibraryCollection: {e}")))?;

    let mut content_map: BTreeMap<i64, String> = BTreeMap::new();
    if sqlite_table_exists(conn, "AgLibraryCollectionContent") {
        let mut cstmt = conn
            .prepare("SELECT collection, content FROM AgLibraryCollectionContent WHERE content IS NOT NULL")
            .map_err(|e| CatalogError::Io(format!("query AgLibraryCollectionContent: {e}")))?;
        let crows = cstmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| CatalogError::Io(format!("read AgLibraryCollectionContent: {e}")))?;
        for r in crows {
            let (cid, content) =
                r.map_err(|e| CatalogError::Io(format!("row AgLibraryCollectionContent: {e}")))?;
            content_map.insert(cid, content);
        }
    }

    let mut parsed_cols = Vec::new();
    for r in rows {
        let (id_local, name, creation_id, parent, system_only) =
            r.map_err(|e| CatalogError::Io(format!("row AgLibraryCollection: {e}")))?;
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
        let cid = CollectionId::parse(&format!("lr-col-{id_local}"))?;
        let parent_id = parent
            .filter(|p| valid_ids.contains(p))
            .map(|p| CollectionId::parse(&format!("lr-col-{p}")))
            .transpose()?;

        let is_set = creation_id.contains("group");
        let is_smart = creation_id.contains("smart_collection");
        let (role, smart_query) = if is_set {
            (CollectionRole::Set, None)
        } else if is_smart {
            let raw_content = content_map.get(&id_local).map(String::as_str).unwrap_or("");
            match parse_lr_smart_predicate(raw_content) {
                Some(pred) => (CollectionRole::SmartAlbum, Some(pred)),
                None => {
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: "AgLibraryCollectionContent".to_owned(),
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

    if sqlite_table_exists(conn, "AgLibraryCollectionImage") {
        let cols = sqlite_table_columns(conn, "AgLibraryCollectionImage");
        let sql = format!(
            "SELECT collection, image, {} FROM AgLibraryCollectionImage ORDER BY id_local ASC",
            if cols.contains("positionInCollection") {
                "positionInCollection"
            } else {
                "NULL"
            }
        );
        let mut istmt = conn
            .prepare(&sql)
            .map_err(|e| CatalogError::Io(format!("query AgLibraryCollectionImage: {e}")))?;
        let irows = istmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                ))
            })
            .map_err(|e| CatalogError::Io(format!("read AgLibraryCollectionImage: {e}")))?;
        for (idx, r) in irows.enumerate() {
            let (col_local, img_local, pos) =
                r.map_err(|e| CatalogError::Io(format!("row AgLibraryCollectionImage: {e}")))?;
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
                    collection_id: CollectionId::parse(&format!("lr-col-{col_local}"))?,
                    item: vref.clone(),
                    order_key,
                },
            )?;
            state.apply_event(&ev)?;
        }
    }

    Ok(())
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
    // Only match unambiguous single-criterion Lua smart collection rules (`criteria`/`operation`/`value`).
    if trimmed.matches("criteria").count() != 1 {
        return None;
    }
    let extract_field = |key: &str| -> Option<String> {
        let idx = trimmed.find(key)?;
        let rest = trimmed[idx + key.len()..].trim_start();
        let rest = rest.strip_prefix('=')?.trim_start();
        if let Some(q) = rest.strip_prefix('"') {
            let end = q.find('"')?;
            Some(q[..end].to_owned())
        } else {
            let token: String = rest
                .chars()
                .take_while(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '>' | '<' | '=')
                })
                .collect();
            (!token.is_empty()).then_some(token)
        }
    };
    if !matches!(
        extract_field("combine").as_deref(),
        None | Some("intersect" | "union")
    ) {
        return None;
    }
    let criteria = extract_field("criteria")?;
    let operation = extract_field("operation")?;
    let value = extract_field("value")?;
    match (criteria.as_str(), operation.as_str(), value.as_str()) {
        ("rating", ">=", v) => {
            let r = v.parse::<i8>().ok()?;
            Rating::new(r).ok().map(SmartPredicate::RatingGte)
        }
        ("pick", "==", "1") => Some(SmartPredicate::FlagIs(Flag::Pick)),
        ("pick", "==", "-1") => Some(SmartPredicate::FlagIs(Flag::Reject)),
        ("pick", "==", "0") => Some(SmartPredicate::FlagIs(Flag::None)),
        _ => None,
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
    let mut any = false;
    let get_f64 = |name: &str| -> Option<f64> {
        sidecar
            .foreign_attribute(NS_CRS, name)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
    };

    if let Some(ev) = get_f64("Exposure2012").or_else(|| get_f64("Exposure")) {
        delta.ev_delta = Some(ev);
        any = true;
    }
    if let Some(temp) = get_f64("Temperature") {
        delta.wb_temp_k = Some(temp);
        any = true;
    }
    if let Some(tint) = get_f64("Tint") {
        delta.wb_tint = Some(tint);
        any = true;
    }
    if let Some(v) = get_f64("Contrast2012").or_else(|| get_f64("Contrast")) {
        delta.contrast = Some(v);
        any = true;
    }
    if let Some(v) = get_f64("Highlights2012") {
        delta.highlights = Some(v);
        any = true;
    }
    if let Some(v) = get_f64("Shadows2012") {
        delta.shadows = Some(v);
        any = true;
    }
    if let Some(v) = get_f64("Whites2012") {
        delta.whites = Some(v);
        any = true;
    }
    if let Some(v) = get_f64("Blacks2012") {
        delta.blacks = Some(v);
        any = true;
    }
    if let Some(v) = get_f64("Clarity2012") {
        delta.clarity = Some(v);
        any = true;
    }
    if let Some(v) = get_f64("Vibrance") {
        delta.vibrance = Some(v);
        any = true;
    }
    if let Some(v) = get_f64("Saturation") {
        delta.saturation = Some(v);
        any = true;
    }
    if let (Some(top), Some(left), Some(bottom), Some(right)) = (
        get_f64("CropTop"),
        get_f64("CropLeft"),
        get_f64("CropBottom"),
        get_f64("CropRight"),
    ) {
        let angle_deg = get_f64("CropAngle").unwrap_or(0.0);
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
    } else if let Some(angle) = get_f64("CropAngle") {
        delta.rotation_deg = Some(angle);
        any = true;
    }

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

fn parse_crs_into_state_from_dir(
    dir: &Path,
    state: &mut CatalogState,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let mut xmp_paths = Vec::new();
    for entry in walkdir::WalkDir::new(dir).follow_links(false) {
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

    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    for wm in state.actor_watermarks.values() {
        clock.receive(now_ms, wm);
    }
    for xp in xmp_paths {
        let xml = crate::error::read_limited_string(&xp, "XMP", DEFAULT_MAX_XMP_BYTES)?;
        let sidecar = XmpSidecar::parse(&xml)?;
        let rel_os = xp
            .strip_prefix(dir)
            .map_err(|e| CatalogError::Io(e.to_string()))?;
        let rel = sanitize_rel_path(&rel_os.to_string_lossy())?;
        let probe = probe_xmp_paired_media(&xp, &rel, &sidecar)?;
        let asset_id = probe
            .asset_id
            .or(sidecar.asset_id)
            .unwrap_or_else(|| offline_surrogate_id("xmp", rel.as_str()));
        if !state.assets.contains_key(&AssetKey(asset_id)) {
            continue;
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
                merge_edit_delta_if_unset(&mut variant.edit_delta, crs);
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
                &mut clock,
                now_ms,
                CatalogOp::UpsertVariant { asset_id, variant },
            )?;
            state.apply_event(&ev)?;
        }
    }
    Ok(())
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

fn merge_edit_delta_if_unset(dst: &mut EditDelta, src: &EditDelta) {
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
}
