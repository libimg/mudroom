use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::{
    adapter::{
        CatalogExporter, CatalogImporter, ConversionDirection, ConversionReport, ExportOptions,
        ExportTarget, FidelityTier, FieldDiagnostic, ImportOptions, ImportOutput, ImportSource,
    },
    common::{
        ImportedAssetInfo, apply_sidecar_to_state, asset_export_rel_path, collect_xmp_files_in_dir,
        coredata_to_iso8601, dir_endpoint_uri, existing_or_master_variant,
        export_assets_to_xmp_dir, hash_file_blake3, load_best_sidecar_for_asset, make_event,
        mark_asset_surrogate, non_empty_parent, now_unix_ms, offline_surrogate_id,
        open_sqlite_readonly, probe_xmp_paired_media, sanitize_rel_path, sqlite_table_columns,
        sqlite_table_exists,
    },
    crdt::{CatalogOp, CatalogState, DEFAULT_MAX_SNAPSHOT_BYTES, HlcClock},
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        AssetKey, ClusterId, CollectionId, CollectionKind, CollectionRole, FaceRegion, Flag,
        GpsCoords, LocationBinding, PairKey, PairKind, PersonId, RegionId, RegionKind, RegionRect,
        RegionSubject, TagPath, TagProvenance, VariantRef,
    },
    xmp::{DEFAULT_MAX_XMP_BYTES, XmpSidecar},
};

/// Default JSON manifest file name for offline Apple Photos export/import bundles.
pub const APPLE_PHOTOS_MANIFEST_NAME: &str = "apple_photos_manifest.json";

const PASSTHROUGH_APPLE_AAE_KEY: &str = "apple_aae";

/// Read-only `.photoslibrary` / PhotoKit export bundle + XMP bridge adapter for **Apple Photos**.
#[derive(Debug, Default, Clone, Copy)]
pub struct ApplePhotosAdapter;

/// JSON manifest format for cross-platform Apple Photos export/import bundles.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApplePhotosManifest {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Album/folder hierarchy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub albums: Vec<ApplePhotosManifestAlbum>,
    /// Asset entries with PhotoKit metadata & companion sidecar refs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<ApplePhotosManifestAsset>,
}

/// Album or folder entry inside [`ApplePhotosManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplePhotosManifestAlbum {
    /// Stable album identifier.
    pub id: String,
    /// Display title.
    pub title: String,
    /// Optional parent folder ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// `true` for folder container, `false` for album.
    #[serde(default)]
    pub is_folder: bool,
    /// Ordered relative asset paths or UUIDs belonging to this album.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asset_refs: Vec<String>,
}

/// Asset entry inside [`ApplePhotosManifest`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApplePhotosManifestAsset {
    /// Relative path to unmodified original media file.
    pub rel_path: String,
    /// Optional PhotoKit local identifier / UUID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Optional `blake3` hex digest if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    /// Apple Photos favorite heart (`isFavorite`).
    #[serde(default)]
    pub is_favorite: bool,
    /// Apple Photos hidden state (`isHidden`).
    #[serde(default)]
    pub is_hidden: bool,
    /// Asset title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Asset caption / description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Capture timestamp (ISO-8601).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<String>,
    /// Optional GPS coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gps: Option<GpsCoords>,
    /// Keywords (`dc:subject` / Photos keywords).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// Optional pairing group ID (Live Photo / burst / RAW+JPEG).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_id: Option<String>,
    /// Optional pairing kind (`"live_photo"`, `"burst"`, `"raw_plus_jpeg"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_kind: Option<String>,
    /// Optional relative `.aae` sidecar path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aae_path: Option<String>,
}

impl CatalogImporter for ApplePhotosAdapter {
    fn format_id(&self) -> &'static str {
        "apple_photos"
    }

    fn import(&self, source: &ImportSource, opts: &ImportOptions) -> Result<ImportOutput> {
        let mut report = ConversionReport::new(
            CatalogImporter::format_id(self),
            ConversionDirection::Import,
            false,
        );
        report.attach_policy(&opts.policy);

        match source {
            ImportSource::Bytes { name, data } => {
                let text = std::str::from_utf8(data).map_err(|e| CatalogError::InvalidField {
                    field: "source".to_owned(),
                    detail: format!("apple_photos Bytes must be UTF-8: {e}"),
                })?;
                if name.to_ascii_lowercase().ends_with(".json")
                    || text.trim_start().starts_with('{')
                {
                    let manifest: ApplePhotosManifest = serde_json::from_str(text)
                        .map_err(|e| CatalogError::Json(format!("apple_photos manifest: {e}")))?;
                    import_manifest(&manifest, None, opts, &mut report)
                } else {
                    let rel = sanitize_rel_path(name)?;
                    import_apple_xmp_pairs(
                        vec![(rel, text.to_owned(), None, None)],
                        opts,
                        &mut report,
                    )
                }
            }
            ImportSource::Sidecars(pairs) => {
                let items = pairs
                    .iter()
                    .map(|(rel, xml)| (rel.clone(), xml.clone(), None, None))
                    .collect();
                import_apple_xmp_pairs(items, opts, &mut report)
            }
            ImportSource::Path(path) => {
                if !path.exists() {
                    return Err(CatalogError::NotFound(format!(
                        "Apple Photos source '{}' does not exist",
                        path.display()
                    )));
                }
                if path.is_file() {
                    if is_sqlite_path(path) {
                        let parent = non_empty_parent(path);
                        let library_root = if parent
                            .file_name()
                            .is_some_and(|n| n.eq_ignore_ascii_case("database"))
                        {
                            non_empty_parent(parent)
                        } else {
                            parent
                        };
                        import_photos_sqlite(path, library_root, opts, &mut report)
                    } else if path
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                    {
                        let raw =
                            read_limited_string(path, "manifest", DEFAULT_MAX_SNAPSHOT_BYTES)?;
                        let manifest: ApplePhotosManifest =
                            serde_json::from_str(&raw).map_err(|e| {
                                CatalogError::Json(format!("apple_photos manifest: {e}"))
                            })?;
                        let root_dir = non_empty_parent(path);
                        import_manifest(&manifest, Some(root_dir), opts, &mut report)
                    } else if path
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("xmp"))
                    {
                        let parent = non_empty_parent(path);
                        let ep = dir_endpoint_uri(parent)?;
                        let fname = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .ok_or_else(|| {
                                CatalogError::InvalidPath("missing XMP filename".into())
                            })?;
                        let rel = RelPath::parse(&fname)?;
                        let xml = read_limited_string(path, "XMP", DEFAULT_MAX_XMP_BYTES)?;
                        import_apple_xmp_pairs(
                            vec![(rel, xml, Some(path.clone()), Some(ep))],
                            opts,
                            &mut report,
                        )
                    } else {
                        Err(CatalogError::invalid_field(
                            "source",
                            format!(
                                "unsupported Apple Photos file '{}'; expected Photos.sqlite, manifest JSON, or .xmp",
                                path.display()
                            ),
                        ))
                    }
                } else {
                    // Directory: `.photoslibrary`, exported manifest bundle, or XMP directory.
                    if let Some(sqlite_path) = find_photos_sqlite(path) {
                        import_photos_sqlite(&sqlite_path, path, opts, &mut report)
                    } else if let Some(manifest_path) = find_manifest_in_dir(path) {
                        let raw = read_limited_string(
                            &manifest_path,
                            "manifest",
                            DEFAULT_MAX_SNAPSHOT_BYTES,
                        )?;
                        let manifest: ApplePhotosManifest =
                            serde_json::from_str(&raw).map_err(|e| {
                                CatalogError::Json(format!("apple_photos manifest: {e}"))
                            })?;
                        import_manifest(&manifest, Some(path), opts, &mut report)
                    } else {
                        let ep = dir_endpoint_uri(path)?;
                        let xmp_paths = collect_xmp_files_in_dir(path)?;
                        let mut items = Vec::with_capacity(xmp_paths.len());
                        for p in xmp_paths {
                            let rel_os = p
                                .strip_prefix(path)
                                .map_err(|e| CatalogError::Io(e.to_string()))?;
                            let rel = sanitize_rel_path(&rel_os.to_string_lossy())?;
                            let xml = read_limited_string(&p, "XMP", DEFAULT_MAX_XMP_BYTES)?;
                            items.push((rel, xml, Some(p), Some(ep.clone())));
                        }
                        import_apple_xmp_pairs(items, opts, &mut report)
                    }
                }
            }
            ImportSource::Uri(_) => Err(CatalogError::invalid_field(
                "source",
                "apple_photos adapter expects a local Path, Sidecars, or Bytes source",
            )),
        }
    }
}

impl CatalogExporter for ApplePhotosAdapter {
    fn format_id(&self) -> &'static str {
        "apple_photos"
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
                export_apple_photos_bundle(catalog, None, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(path) => {
                if is_photoslibrary_or_sqlite(path) {
                    return Err(CatalogError::Conflict(format!(
                        "refusing to write directly into Apple Photos internal store '{}'; export to an offline bundle directory + XMP instead",
                        path.display()
                    )));
                }
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_apple_photos_bundle(catalog, Some(path), &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Uri(_) => Err(CatalogError::invalid_field(
                "target",
                "apple_photos adapter expects a local export directory Path or DryRun",
            )),
        }
    }
}

fn is_sqlite_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "sqlite" | "sqlite3" | "db"))
}

fn is_photoslibrary_or_sqlite(p: &Path) -> bool {
    if is_sqlite_path(p) {
        return true;
    }
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let has_photoslibrary_anc = |path: &Path| {
        path.ancestors().any(|anc| {
            anc.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("photoslibrary"))
                || (anc.is_dir() && find_photos_sqlite(anc).is_some())
        })
    };
    if has_photoslibrary_anc(&abs) {
        return true;
    }
    // Resolve symlinks on `p` or its nearest existing ancestor so symlinked `.photoslibrary` targets cannot bypass the guard.
    let mut cur = Some(abs.as_path());
    while let Some(cand) = cur {
        if let Ok(canon) = std::fs::canonicalize(cand) {
            return has_photoslibrary_anc(&canon) || is_sqlite_path(&canon);
        }
        cur = cand.parent();
    }
    false
}

fn find_photos_sqlite(dir: &Path) -> Option<PathBuf> {
    for rel in [
        "database/Photos.sqlite",
        "Photos.sqlite",
        "Database/photos.db",
        "database/photos.db",
    ] {
        let cand = dir.join(rel);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_manifest_in_dir(dir: &Path) -> Option<PathBuf> {
    for name in [
        APPLE_PHOTOS_MANIFEST_NAME,
        ".photos_export.json",
        "manifest.json",
    ] {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn import_apple_xmp_pairs(
    items: Vec<(RelPath, String, Option<PathBuf>, Option<EndpointUri>)>,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    for (rel, xml, disk_path, endpoint_uri) in items {
        let sidecar = XmpSidecar::parse(&xml)?;
        let mut byte_len = None;
        let mut media_rel = rel.clone();
        let mut media_present = false;
        let mut hashed_id = None;
        let mut format = None;
        if let Some(ref xmp_file) = disk_path {
            let probe = probe_xmp_paired_media(xmp_file, &rel, &sidecar)?;
            hashed_id = probe.asset_id;
            byte_len = probe.byte_len;
            media_rel = probe.media_rel;
            media_present = probe.present;
            format = probe.format;
        } else if let Some(stripped) = rel.as_str().strip_suffix(".xmp")
            && let Ok(r) = RelPath::parse(stripped)
        {
            media_rel = r;
        }

        let (asset_id, is_surrogate) = match (hashed_id, sidecar.asset_id) {
            (Some(h), _) => (h, false),
            (None, Some(id)) => (id, false),
            (None, None) => (
                offline_surrogate_id("apple_photos", media_rel.as_str()),
                true,
            ),
        };

        let location = endpoint_uri.map(|ep| LocationBinding {
            endpoint_uri: ep,
            rel_path: media_rel.clone(),
            role: crate::model::LocationRole::Original,
            present: media_present,
            byte_len,
            mtime_ns: None,
            sidecar_path: Some(rel.clone()),
            sidecar_blake3: Some(AssetId(blake3::hash(xml.as_bytes()))),
        });

        apply_sidecar_to_state(
            &mut state,
            &mut clock,
            now_ms,
            ImportedAssetInfo {
                asset_id,
                byte_len,
                format,
                pair_key: None,
                location,
            },
            &sidecar,
        )?;
        if is_surrogate {
            mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
        }

        if let Some(ref xmp_file) = disk_path
            && let Some(aae_xml) = find_aae_beside_media(xmp_file.parent(), &media_rel)?
        {
            let mut variant = existing_or_master_variant(&state, asset_id);
            variant
                .foreign_passthrough
                .insert(PASSTHROUGH_APPLE_AAE_KEY.to_owned(), aae_xml);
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
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "apple_photos:aae".to_owned(),
                asset_id: Some(asset_id),
                path: Some(media_rel.to_string()),
                message: "preserved Apple Photos .aae adjustment envelope verbatim".to_owned(),
            });
        }

        report.assets_processed += 1;
        report.assets_created += 1;
    }

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn find_aae_beside_media(dir: Option<&Path>, media_rel: &RelPath) -> Result<Option<String>> {
    let Some(dir) = dir else {
        return Ok(None);
    };
    let (stem, _) = media_rel.stem_and_ext();
    for cand_name in [
        format!("{}.aae", media_rel.file_name()),
        format!("{}.AAE", media_rel.file_name()),
        format!("{stem}.aae"),
        format!("{stem}.AAE"),
    ] {
        let p = dir.join(cand_name);
        if p.is_file() {
            let xml = read_limited_string(&p, "AAE", DEFAULT_MAX_XMP_BYTES)?;
            return Ok(Some(xml));
        }
    }
    Ok(None)
}

fn import_manifest(
    manifest: &ApplePhotosManifest,
    root_dir: Option<&Path>,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    if manifest.schema_version != 1 {
        return Err(CatalogError::UnsupportedSchemaVersion(
            manifest.schema_version,
        ));
    }
    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    let endpoint_uri = match root_dir {
        Some(d) => Some(dir_endpoint_uri(d)?),
        None => None,
    };

    let mut ref_to_asset: BTreeMap<String, AssetId> = BTreeMap::new();

    for entry in &manifest.assets {
        let rel_path = sanitize_rel_path(&entry.rel_path)?;
        let disk_media = root_dir.map(|d| d.join(rel_path.as_str()));
        let (present, byte_len, physical_id) = match disk_media.as_ref().filter(|p| p.is_file()) {
            Some(p) => {
                let (id, len) = hash_file_blake3(p)?;
                (true, Some(len), Some(id))
            }
            None => (false, None, None),
        };

        let sidecar_xmp = match root_dir {
            Some(root) => {
                let parent = rel_path.parent_dir();
                let dir = if parent.is_empty() {
                    root.to_path_buf()
                } else {
                    root.join(parent)
                };
                load_best_sidecar_for_asset(&dir, &rel_path, physical_id, &opts.policy, report)?
            }
            None => None,
        };

        let manifest_id = match entry.blake3.as_deref() {
            Some(h) => match AssetId::from_hex(h) {
                Ok(id) => Some(id),
                Err(err) => {
                    report.warnings.push(format!(
                        "ignored invalid blake3 digest '{h}' for '{}': {err}",
                        rel_path
                    ));
                    None
                }
            },
            None => None,
        };
        let (asset_id, is_surrogate) = match (
            physical_id,
            manifest_id,
            sidecar_xmp.as_ref().and_then(|(_, s)| s.asset_id),
        ) {
            (Some(id), _, _) => (id, false),
            (None, Some(id), _) => (id, false),
            (None, None, Some(id)) => (id, false),
            (None, None, None) => {
                let key = entry
                    .uuid
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(rel_path.as_str());
                let id = offline_surrogate_id("apple_photos", key);
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "mudroom:Blake3".to_owned(),
                    asset_id: Some(id),
                    path: Some(rel_path.to_string()),
                    message: "original media offline; assigned deterministic offline surrogate ID"
                        .to_owned(),
                });
                (id, true)
            }
        };

        ref_to_asset.insert(entry.rel_path.clone(), asset_id);
        ref_to_asset.insert(rel_path.to_string(), asset_id);
        if let Some(ref uuid) = entry.uuid {
            ref_to_asset.insert(uuid.clone(), asset_id);
        }

        let (stem, ext) = rel_path.stem_and_ext();
        let format = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
        let pair_key = entry.pair_id.as_deref().map(|pid| {
            let kind = match entry.pair_kind.as_deref() {
                Some("live_photo") => PairKind::LivePhoto,
                Some("burst") => PairKind::Burst,
                Some("bracket") => PairKind::Bracket,
                _ => PairKind::RawJpeg,
            };
            PairKey {
                kind,
                stem: stem.to_owned(),
                capture_time: entry.capture_time.clone(),
                camera_serial: None,
                group_id: Some(pid.to_owned()),
            }
        });
        let location = endpoint_uri.clone().map(|ep| LocationBinding {
            endpoint_uri: ep,
            rel_path: rel_path.clone(),
            role: crate::model::LocationRole::Original,
            present,
            byte_len,
            mtime_ns: None,
            sidecar_path: sidecar_xmp.as_ref().map(|(r, _)| r.clone()),
            sidecar_blake3: None,
        });

        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertAsset {
                asset_id,
                byte_len,
                format,
                pair_key,
            },
        )?;
        state.apply_event(&ev)?;
        if is_surrogate {
            mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
        }

        if let Some((_, ref sc)) = sidecar_xmp {
            apply_sidecar_to_state(
                &mut state,
                &mut clock,
                now_ms,
                ImportedAssetInfo {
                    asset_id,
                    byte_len,
                    format: None,
                    pair_key: None,
                    location: location.clone(),
                },
                sc,
            )?;
        } else if let Some(binding) = location {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertLocation { asset_id, binding },
            )?;
            state.apply_event(&ev)?;
        }

        if let Some(ref title) = entry.title {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetTitle {
                    asset_id,
                    title: Some(title.clone()),
                },
            )?;
            state.apply_event(&ev)?;
        }
        if let Some(ref desc) = entry.description {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetDescription {
                    asset_id,
                    description: Some(desc.clone()),
                },
            )?;
            state.apply_event(&ev)?;
        }
        if entry.capture_time.is_some() || entry.gps.is_some() {
            let sc_meta = sidecar_xmp.as_ref().map(|(_, s)| &s.metadata);
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetCaptureInfo {
                    asset_id,
                    capture_time: entry
                        .capture_time
                        .clone()
                        .or_else(|| sc_meta.and_then(|m| m.capture_time.clone())),
                    camera_make: sc_meta.and_then(|m| m.camera_make.clone()),
                    camera_model: sc_meta.and_then(|m| m.camera_model.clone()),
                    lens: sc_meta.and_then(|m| m.lens.clone()),
                    orientation: sc_meta.and_then(|m| m.orientation),
                    gps: entry.gps.or_else(|| sc_meta.and_then(|m| m.gps)),
                },
            )?;
            state.apply_event(&ev)?;
        }
        for kw in &entry.keywords {
            if let Ok(tp) = TagPath::parse(kw) {
                let ev = make_event(&mut clock, now_ms, CatalogOp::AddTag { asset_id, tag: tp })?;
                state.apply_event(&ev)?;
            }
        }

        if entry.is_hidden {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetFlag {
                    asset_id,
                    flag: Flag::Reject,
                },
            )?;
            state.apply_event(&ev)?;
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "apple_photos:isHidden".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "mapped Apple Photos isHidden=true to approximate Flag::Reject".to_owned(),
            });
        } else if entry.is_favorite {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetFlag {
                    asset_id,
                    flag: Flag::Pick,
                },
            )?;
            state.apply_event(&ev)?;
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "apple_photos:isFavorite".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "mapped Apple Photos isFavorite=true to approximate Flag::Pick".to_owned(),
            });
        }

        let aae_xml = if let Some(ref aae_rel) = entry.aae_path
            && let Some(root) = root_dir
        {
            let clean = sanitize_rel_path(aae_rel)?;
            let p = root.join(clean.as_str());
            if p.is_file() {
                Some(read_limited_string(&p, "AAE", DEFAULT_MAX_XMP_BYTES)?)
            } else {
                None
            }
        } else if let Some(root) = root_dir {
            find_aae_beside_media(Some(&root.join(rel_path.parent_dir())), &rel_path)?
        } else {
            None
        };

        if let Some(aae) = aae_xml {
            let mut variant = existing_or_master_variant(&state, asset_id);
            variant
                .foreign_passthrough
                .insert(PASSTHROUGH_APPLE_AAE_KEY.to_owned(), aae);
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
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "apple_photos:aae".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "preserved Apple Photos .aae adjustment envelope verbatim".to_owned(),
            });
        }

        report.assets_processed += 1;
        report.assets_created += 1;
    }

    let mut raw_id_to_col: BTreeMap<String, CollectionId> = BTreeMap::new();
    let mut resolved_albums: Vec<(CollectionId, &ApplePhotosManifestAlbum)> =
        Vec::with_capacity(manifest.albums.len());
    for (idx, album) in manifest.albums.iter().enumerate() {
        let cid = CollectionId::parse(&sanitize_col_id(&album.id, "ap-album", idx))?;
        raw_id_to_col.insert(album.id.clone(), cid.clone());
        resolved_albums.push((cid, album));
    }

    for (idx, (cid, album)) in resolved_albums.into_iter().enumerate() {
        let parent_id = album
            .parent_id
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .and_then(|p| raw_id_to_col.get(p).cloned())
            .filter(|pid| pid != &cid);
        let role = if album.is_folder {
            CollectionRole::Set
        } else {
            CollectionRole::Album
        };
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertCollection {
                id: cid.clone(),
                name: album.title.clone(),
                parent_id,
                role,
                sort_order: idx as i64,
                smart_query: None,
            },
        )?;
        state.apply_event(&ev)?;
        if !album.is_folder {
            let items: Vec<VariantRef> = album
                .asset_refs
                .iter()
                .filter_map(|r| ref_to_asset.get(r).copied().map(VariantRef::master))
                .collect();
            for (item_idx, item) in items.into_iter().enumerate() {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::AddCollectionItem {
                        collection_id: cid.clone(),
                        item,
                        order_key: item_idx as f64,
                    },
                )?;
                state.apply_event(&ev)?;
            }
        }
        report.collections_processed += 1;
    }

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn sanitize_col_id(raw: &str, prefix: &str, idx: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        format!("{prefix}-{idx}")
    } else {
        trimmed.chars().take(120).collect()
    }
}

#[derive(Debug, Clone)]
struct ApAssetRow {
    pk: i64,
    uuid: Option<String>,
    filename: String,
    disk_filename: Option<String>,
    directory: String,
    favorite: bool,
    hidden: bool,
    date_created: Option<f64>,
    latitude: Option<f64>,
    longitude: Option<f64>,
    media_group_uuid: Option<String>,
    burst_uuid: Option<String>,
    title: Option<String>,
    description: Option<String>,
    camera_make: Option<String>,
    camera_model: Option<String>,
    lens: Option<String>,
}

fn import_photos_sqlite(
    db_path: &Path,
    library_root: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let (conn, _guard) = open_sqlite_readonly(db_path, opts.ignore_locks, report)?;
    if !sqlite_table_exists(&conn, "ZASSET") {
        return Err(CatalogError::invalid_field(
            "apple_photos",
            format!(
                "'{}' is missing required Apple Photos ZASSET table",
                db_path.display()
            ),
        ));
    }

    let assets_rows = load_ap_assets(&conn)?;

    let originals_root = if library_root.join("originals").is_dir() {
        library_root.join("originals")
    } else if library_root.join("Masters").is_dir() {
        library_root.join("Masters")
    } else {
        library_root.to_path_buf()
    };
    let endpoint_uri = dir_endpoint_uri(&originals_root)?;

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    let mut pk_to_asset: BTreeMap<i64, AssetId> = BTreeMap::new();

    for row in assets_rows {
        let dir_trimmed = row.directory.trim_matches('/');
        let raw_rel = if dir_trimmed.is_empty() {
            row.filename.clone()
        } else {
            format!("{dir_trimmed}/{}", row.filename)
        };
        let mut rel_path = sanitize_rel_path(&raw_rel)?;
        let mut disk_media = originals_root.join(rel_path.as_str());
        if !disk_media.is_file()
            && let Some(ref disk_fname) = row.disk_filename
            && !disk_fname.is_empty()
            && disk_fname != &row.filename
        {
            let uuid_raw = if dir_trimmed.is_empty() {
                disk_fname.clone()
            } else {
                format!("{dir_trimmed}/{disk_fname}")
            };
            if let Ok(uuid_rel) = sanitize_rel_path(&uuid_raw) {
                let cand = originals_root.join(uuid_rel.as_str());
                if cand.is_file() {
                    disk_media = cand;
                    rel_path = uuid_rel;
                }
            }
        }
        let (present, byte_len, physical_id) = if disk_media.is_file() {
            let (id, len) = hash_file_blake3(&disk_media)?;
            (true, Some(len), Some(id))
        } else {
            (false, None, None)
        };

        let (asset_id, is_surrogate) = if let Some(id) = physical_id {
            (id, false)
        } else {
            let key = row
                .uuid
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(rel_path.as_str());
            let id = offline_surrogate_id("apple_photos", key);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "mudroom:Blake3".to_owned(),
                asset_id: Some(id),
                path: Some(rel_path.to_string()),
                message: "original media offline in .photoslibrary; assigned deterministic offline surrogate ID".to_owned(),
            });
            (id, true)
        };
        pk_to_asset.insert(row.pk, asset_id);

        let (stem, ext) = rel_path.stem_and_ext();
        let format = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
        let capture_time_str = row.date_created.and_then(coredata_to_iso8601);
        let pair_key = if let Some(ref mg) = row.media_group_uuid
            && !mg.is_empty()
        {
            Some(PairKey {
                kind: PairKind::LivePhoto,
                stem: stem.to_owned(),
                capture_time: capture_time_str.clone(),
                camera_serial: None,
                group_id: Some(mg.clone()),
            })
        } else if let Some(ref bu) = row.burst_uuid
            && !bu.is_empty()
        {
            Some(PairKey {
                kind: PairKind::Burst,
                stem: stem.to_owned(),
                capture_time: capture_time_str.clone(),
                camera_serial: None,
                group_id: Some(bu.clone()),
            })
        } else {
            None
        };

        let location = LocationBinding {
            endpoint_uri: endpoint_uri.clone(),
            rel_path: rel_path.clone(),
            role: crate::model::LocationRole::Original,
            present,
            byte_len,
            mtime_ns: None,
            sidecar_path: None,
            sidecar_blake3: None,
        };

        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertAsset {
                asset_id,
                byte_len,
                format,
                pair_key,
            },
        )?;
        state.apply_event(&ev)?;
        if is_surrogate {
            mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
        }
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertLocation {
                asset_id,
                binding: location,
            },
        )?;
        state.apply_event(&ev)?;

        if let Some(ref t) = row.title
            && !t.trim().is_empty()
        {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetTitle {
                    asset_id,
                    title: Some(t.trim().to_owned()),
                },
            )?;
            state.apply_event(&ev)?;
        }
        if let Some(ref d) = row.description
            && !d.trim().is_empty()
        {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetDescription {
                    asset_id,
                    description: Some(d.trim().to_owned()),
                },
            )?;
            state.apply_event(&ev)?;
        }

        let capture_time = row.date_created.and_then(coredata_to_iso8601);
        let gps = match (row.latitude, row.longitude) {
            (Some(lat), Some(lon))
                if lat.is_finite()
                    && lon.is_finite()
                    && (lat - (-180.0)).abs() > 1e-6
                    && (lon - (-180.0)).abs() > 1e-6 =>
            {
                Some(GpsCoords {
                    latitude: lat,
                    longitude: lon,
                    altitude_m: None,
                })
            }
            _ => None,
        };
        if capture_time.is_some()
            || gps.is_some()
            || row.camera_make.is_some()
            || row.camera_model.is_some()
            || row.lens.is_some()
        {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetCaptureInfo {
                    asset_id,
                    capture_time,
                    camera_make: row.camera_make,
                    camera_model: row.camera_model,
                    lens: row.lens,
                    orientation: None,
                    gps,
                },
            )?;
            state.apply_event(&ev)?;
        }

        if row.hidden {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetFlag {
                    asset_id,
                    flag: Flag::Reject,
                },
            )?;
            state.apply_event(&ev)?;
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "apple_photos:ZHIDDEN".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "mapped ZASSET.ZHIDDEN=1 to approximate Flag::Reject".to_owned(),
            });
        } else if row.favorite {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetFlag {
                    asset_id,
                    flag: Flag::Pick,
                },
            )?;
            state.apply_event(&ev)?;
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "apple_photos:ZFAVORITE".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "mapped ZASSET.ZFAVORITE=1 to approximate Flag::Pick".to_owned(),
            });
        }

        // Check sidecar `.aae` under `sidecars/` or alongside original
        let aae_opt = find_aae_beside_media(disk_media.parent(), &rel_path)?.or_else(|| {
            find_aae_beside_media(Some(&library_root.join("sidecars")), &rel_path)
                .ok()
                .flatten()
        });
        if let Some(aae) = aae_opt {
            let mut variant = existing_or_master_variant(&state, asset_id);
            variant
                .foreign_passthrough
                .insert(PASSTHROUGH_APPLE_AAE_KEY.to_owned(), aae);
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
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "apple_photos:aae".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "preserved .aae adjustment envelope verbatim".to_owned(),
            });
        }

        report.assets_processed += 1;
        report.assets_created += 1;
    }

    // Load keywords if ZKEYWORD + Z_*KEYWORDS exist
    for (asset_pk, kw) in load_ap_keywords(&conn)? {
        if let Some(&asset_id) = pk_to_asset.get(&asset_pk)
            && let Ok(tp) = TagPath::parse(&kw)
        {
            let ev = make_event(&mut clock, now_ms, CatalogOp::AddTag { asset_id, tag: tp })?;
            state.apply_event(&ev)?;
        }
    }

    // Load albums & folders from ZGENERICALBUM
    import_ap_albums(&conn, &pk_to_asset, &mut state, &mut clock, now_ms, report)?;

    // Load detected faces & named people from ZDETECTEDFACE + ZPERSON
    import_ap_faces(
        &conn,
        &pk_to_asset,
        &mut state,
        &mut clock,
        now_ms,
        &opts.actor_id,
    )?;

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn load_ap_assets(conn: &Connection) -> Result<Vec<ApAssetRow>> {
    let cols = sqlite_table_columns(conn, "ZASSET");
    let sel_uuid = if cols.contains("ZUUID") {
        "a.ZUUID"
    } else {
        "NULL"
    };
    let sel_dir = if cols.contains("ZDIRECTORY") {
        "a.ZDIRECTORY"
    } else {
        "''"
    };
    let sel_fav = if cols.contains("ZFAVORITE") {
        "a.ZFAVORITE"
    } else {
        "0"
    };
    let sel_hid = if cols.contains("ZHIDDEN") {
        "a.ZHIDDEN"
    } else {
        "0"
    };
    let sel_dc = if cols.contains("ZDATECREATED") {
        "a.ZDATECREATED"
    } else {
        "NULL"
    };
    let sel_lat = if cols.contains("ZLATITUDE") {
        "a.ZLATITUDE"
    } else {
        "NULL"
    };
    let sel_lon = if cols.contains("ZLONGITUDE") {
        "a.ZLONGITUDE"
    } else {
        "NULL"
    };
    let sel_mg = if cols.contains("ZMEDIAGROUPUUID") {
        "a.ZMEDIAGROUPUUID"
    } else {
        "NULL"
    };
    let sel_burst = if cols.contains("ZBURSTUUID") {
        "a.ZBURSTUUID"
    } else {
        "NULL"
    };

    let has_add = sqlite_table_exists(conn, "ZADDITIONALASSETATTRIBUTES");
    let add_cols = if has_add {
        sqlite_table_columns(conn, "ZADDITIONALASSETATTRIBUTES")
    } else {
        BTreeSet::new()
    };
    let has_desc = sqlite_table_exists(conn, "ZASSETDESCRIPTION");

    let join_add = if has_add && add_cols.contains("ZASSET") {
        "LEFT JOIN ZADDITIONALASSETATTRIBUTES aa ON aa.ZASSET = a.Z_PK"
    } else {
        ""
    };
    let sel_title = if !join_add.is_empty() && add_cols.contains("ZTITLE") {
        "aa.ZTITLE"
    } else if cols.contains("ZTITLE") {
        "a.ZTITLE"
    } else {
        "NULL"
    };
    let sel_orig = if !join_add.is_empty() && add_cols.contains("ZORIGINALFILENAME") {
        "COALESCE(aa.ZORIGINALFILENAME, a.ZFILENAME)"
    } else {
        "a.ZFILENAME"
    };
    let sel_disk_fname = if cols.contains("ZFILENAME") {
        "a.ZFILENAME"
    } else {
        "NULL"
    };

    let join_desc = if has_desc && !join_add.is_empty() && add_cols.contains("ZASSETDESCRIPTION") {
        "LEFT JOIN ZASSETDESCRIPTION d ON d.Z_PK = aa.ZASSETDESCRIPTION"
    } else {
        ""
    };
    let sel_desc = if !join_desc.is_empty() {
        "d.ZLONGDESCRIPTION"
    } else {
        "NULL"
    };

    let has_ext = sqlite_table_exists(conn, "ZEXTENDEDATTRIBUTES");
    let ext_cols = if has_ext {
        sqlite_table_columns(conn, "ZEXTENDEDATTRIBUTES")
    } else {
        BTreeSet::new()
    };
    let join_ext = if has_ext && ext_cols.contains("ZASSET") {
        "LEFT JOIN ZEXTENDEDATTRIBUTES ea ON ea.ZASSET = a.Z_PK"
    } else {
        ""
    };
    let sel_make = if !join_ext.is_empty() && ext_cols.contains("ZCAMERAMAKE") {
        "ea.ZCAMERAMAKE"
    } else {
        "NULL"
    };
    let sel_model = if !join_ext.is_empty() && ext_cols.contains("ZCAMERAMODEL") {
        "ea.ZCAMERAMODEL"
    } else {
        "NULL"
    };
    let sel_lens = if !join_ext.is_empty() && ext_cols.contains("ZLENSMODEL") {
        "ea.ZLENSMODEL"
    } else {
        "NULL"
    };
    let sel_lat_eff = if !join_ext.is_empty() && ext_cols.contains("ZLATITUDE") {
        if cols.contains("ZLATITUDE") {
            "COALESCE(NULLIF(a.ZLATITUDE, -180.0), ea.ZLATITUDE)"
        } else {
            "ea.ZLATITUDE"
        }
    } else {
        sel_lat
    };
    let sel_lon_eff = if !join_ext.is_empty() && ext_cols.contains("ZLONGITUDE") {
        if cols.contains("ZLONGITUDE") {
            "COALESCE(NULLIF(a.ZLONGITUDE, -180.0), ea.ZLONGITUDE)"
        } else {
            "ea.ZLONGITUDE"
        }
    } else {
        sel_lon
    };
    let where_clause = if cols.contains("ZTRASHEDSTATE") {
        "WHERE COALESCE(a.ZTRASHEDSTATE, 0) = 0"
    } else {
        ""
    };

    let sql = format!(
        "SELECT a.Z_PK, {sel_uuid}, {sel_orig}, {sel_dir}, {sel_fav}, {sel_hid}, {sel_dc}, {sel_lat_eff}, {sel_lon_eff}, {sel_mg}, {sel_burst}, {sel_title}, {sel_desc}, {sel_disk_fname}, {sel_make}, {sel_model}, {sel_lens}
         FROM ZASSET a {join_add} {join_desc} {join_ext}
         {where_clause}
         ORDER BY a.Z_PK ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZASSET: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(ApAssetRow {
                pk: row.get(0)?,
                uuid: row.get(1)?,
                filename: row
                    .get::<_, Option<String>>(2)?
                    .unwrap_or_else(|| "IMG.BIN".to_owned()),
                disk_filename: row.get(13)?,
                directory: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                favorite: row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
                hidden: row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0,
                date_created: row.get(6)?,
                latitude: row.get(7)?,
                longitude: row.get(8)?,
                media_group_uuid: row.get(9)?,
                burst_uuid: row.get(10)?,
                title: row.get(11)?,
                description: row.get(12)?,
                camera_make: row.get(14)?,
                camera_model: row.get(15)?,
                lens: row.get(16)?,
            })
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| CatalogError::Io(e.to_string()))?);
    }
    Ok(out)
}

fn is_valid_sqlite_ident(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn load_ap_keywords(conn: &Connection) -> Result<Vec<(i64, String)>> {
    let mut out = Vec::new();
    if !sqlite_table_exists(conn, "ZKEYWORD") {
        return Ok(out);
    }
    // Locate Z_*KEYWORDS join table connecting ZASSET (via ZADDITIONALASSETATTRIBUTES) and ZKEYWORD.
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'Z\\_%KEYWORDS' ESCAPE '\\'")
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    let join_tables: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| CatalogError::Io(e.to_string()))?
        .flatten()
        .filter(|t| is_valid_sqlite_ident(t))
        .collect();

    for jt in join_tables {
        let jcols = sqlite_table_columns(conn, &jt);
        let kw_col = jcols
            .iter()
            .find(|c| {
                c.ends_with("KEYWORDS") && !c.starts_with("Z_FOK_") && is_valid_sqlite_ident(c)
            })
            .cloned();
        let attr_col = jcols
            .iter()
            .find(|c| {
                c.ends_with("ASSETATTRIBUTES")
                    && !c.starts_with("Z_FOK_")
                    && is_valid_sqlite_ident(c)
            })
            .cloned();
        if let (Some(kc), Some(ac)) = (kw_col, attr_col)
            && sqlite_table_exists(conn, "ZADDITIONALASSETATTRIBUTES")
        {
            let sql = format!(
                "SELECT aa.ZASSET, k.ZTITLE FROM \"{jt}\" j
                 JOIN ZADDITIONALASSETATTRIBUTES aa ON aa.Z_PK = j.\"{ac}\"
                 JOIN ZKEYWORD k ON k.Z_PK = j.\"{kc}\""
            );
            if let Ok(mut q) = conn.prepare(&sql)
                && let Ok(rows) =
                    q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
    }
    Ok(out)
}

fn import_ap_albums(
    conn: &Connection,
    pk_to_asset: &BTreeMap<i64, AssetId>,
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    report: &mut ConversionReport,
) -> Result<()> {
    if !sqlite_table_exists(conn, "ZGENERICALBUM") {
        return Ok(());
    }
    let cols = sqlite_table_columns(conn, "ZGENERICALBUM");
    let sel_title = if cols.contains("ZTITLE") {
        "ZTITLE"
    } else {
        "NULL"
    };
    let sel_kind = if cols.contains("ZKIND") { "ZKIND" } else { "2" };
    let sel_parent = if cols.contains("ZPARENTFOLDER") {
        "ZPARENTFOLDER"
    } else {
        "NULL"
    };

    let sql = format!(
        "SELECT Z_PK, {sel_title}, {sel_kind}, {sel_parent} FROM ZGENERICALBUM ORDER BY Z_PK ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZGENERICALBUM: {e}")))?;
    let album_rows: Vec<(i64, Option<String>, i64, Option<i64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| CatalogError::Io(e.to_string()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| CatalogError::Io(e.to_string()))?;

    // Find Z_*ASSETS join table
    let mut jt_stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'Z\\_%ASSETS' ESCAPE '\\'")
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    let join_tables: Vec<String> = jt_stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| CatalogError::Io(e.to_string()))?
        .flatten()
        .filter(|t| is_valid_sqlite_ident(t))
        .collect();

    let mut album_assets: BTreeMap<i64, Vec<VariantRef>> = BTreeMap::new();
    for jt in join_tables {
        let jcols = sqlite_table_columns(conn, &jt);
        let alb_col = jcols
            .iter()
            .find(|c| c.ends_with("ALBUMS") && !c.starts_with("Z_FOK_") && is_valid_sqlite_ident(c))
            .cloned();
        let ast_col = jcols
            .iter()
            .find(|c| c.ends_with("ASSETS") && !c.starts_with("Z_FOK_") && is_valid_sqlite_ident(c))
            .cloned();
        if let (Some(albc), Some(astc)) = (alb_col, ast_col) {
            let sql = format!("SELECT \"{albc}\", \"{astc}\" FROM \"{jt}\"");
            if let Ok(mut q) = conn.prepare(&sql)
                && let Ok(rows) =
                    q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            {
                for (alb_pk, ast_pk) in rows.flatten() {
                    if let Some(&aid) = pk_to_asset.get(&ast_pk) {
                        album_assets
                            .entry(alb_pk)
                            .or_default()
                            .push(VariantRef::master(aid));
                    }
                }
            }
        }
    }

    for (idx, (pk, title_opt, kind, parent_pk)) in album_rows.into_iter().enumerate() {
        let Some(title) = title_opt.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let is_folder = kind == 4000;
        let cid = CollectionId::parse(&format!("ap-album-{pk}"))?;
        let parent_id = parent_pk.and_then(|p| CollectionId::parse(&format!("ap-album-{p}")).ok());
        let ev = make_event(
            clock,
            now_ms,
            CatalogOp::UpsertCollection {
                id: cid.clone(),
                name: title,
                parent_id,
                role: if is_folder {
                    CollectionRole::Set
                } else {
                    CollectionRole::Album
                },
                sort_order: idx as i64,
                smart_query: None,
            },
        )?;
        state.apply_event(&ev)?;

        if !is_folder && let Some(items) = album_assets.remove(&pk) {
            for (item_idx, item) in items.into_iter().enumerate() {
                let ev = make_event(
                    clock,
                    now_ms,
                    CatalogOp::AddCollectionItem {
                        collection_id: cid.clone(),
                        item,
                        order_key: item_idx as f64,
                    },
                )?;
                state.apply_event(&ev)?;
            }
        }
        report.collections_processed += 1;
    }

    Ok(())
}

fn import_ap_faces(
    conn: &Connection,
    pk_to_asset: &BTreeMap<i64, AssetId>,
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    actor_id: &crate::model::ActorId,
) -> Result<()> {
    if !sqlite_table_exists(conn, "ZDETECTEDFACE") {
        return Ok(());
    }
    let fcols = sqlite_table_columns(conn, "ZDETECTEDFACE");
    let asset_col = if fcols.contains("ZASSETFORFACE") {
        "f.ZASSETFORFACE"
    } else if fcols.contains("ZASSET") {
        "f.ZASSET"
    } else {
        return Ok(());
    };
    if !fcols.contains("ZCENTERX") || !fcols.contains("ZCENTERY") || !fcols.contains("ZSIZE") {
        return Ok(());
    }
    let has_person = sqlite_table_exists(conn, "ZPERSON");
    let pcols = if has_person {
        sqlite_table_columns(conn, "ZPERSON")
    } else {
        BTreeSet::new()
    };
    let person_fk = if fcols.contains("ZPERSONFORFACE") {
        Some("f.ZPERSONFORFACE")
    } else if fcols.contains("ZPERSON") {
        Some("f.ZPERSON")
    } else {
        None
    };
    let join_person = match person_fk {
        Some(fk) if has_person => format!("LEFT JOIN ZPERSON p ON p.Z_PK = {fk}"),
        _ => String::new(),
    };
    let sel_name = if !join_person.is_empty() && pcols.contains("ZDISPLAYNAME") {
        if pcols.contains("ZFULLNAME") {
            "COALESCE(NULLIF(p.ZDISPLAYNAME, ''), p.ZFULLNAME)"
        } else {
            "p.ZDISPLAYNAME"
        }
    } else if !join_person.is_empty() && pcols.contains("ZFULLNAME") {
        "p.ZFULLNAME"
    } else {
        "NULL"
    };
    let sel_uuid = if !join_person.is_empty() && pcols.contains("ZPERSONUUID") {
        "p.ZPERSONUUID"
    } else {
        "NULL"
    };
    let sel_sw = if fcols.contains("ZSOURCEWIDTH") {
        "f.ZSOURCEWIDTH"
    } else {
        "NULL"
    };
    let sel_sh = if fcols.contains("ZSOURCEHEIGHT") {
        "f.ZSOURCEHEIGHT"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT f.Z_PK, {asset_col}, f.ZCENTERX, f.ZCENTERY, f.ZSIZE, {sel_name}, {sel_uuid}, {sel_sw}, {sel_sh}
         FROM ZDETECTEDFACE f {join_person}
         ORDER BY f.Z_PK ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZDETECTEDFACE: {e}")))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<f64>>(2)?,
                r.get::<_, Option<f64>>(3)?,
                r.get::<_, Option<f64>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<f64>>(7)?,
                r.get::<_, Option<f64>>(8)?,
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;

    for r in rows {
        let (face_pk, asset_pk_opt, cx_opt, cy_opt, sz_opt, name_opt, puuid_opt, sw_opt, sh_opt) =
            r.map_err(|e| CatalogError::Io(e.to_string()))?;
        let (Some(asset_pk), Some(cx), Some(cy), Some(sz)) = (asset_pk_opt, cx_opt, cy_opt, sz_opt)
        else {
            continue;
        };
        let Some(&asset_id) = pk_to_asset.get(&asset_pk) else {
            continue;
        };
        if !cx.is_finite() || !cy.is_finite() || !sz.is_finite() || sz <= 0.0 {
            continue;
        }
        // Apple Photos stores Vision/CoreImage normalized coordinates (origin bottom-left -> flip Y to top-left),
        // with ZSIZE normalized to min(ZSOURCEWIDTH, ZSOURCEHEIGHT) when source dimensions are present.
        let (w_norm, h_norm) = match (sw_opt, sh_opt) {
            (Some(sw), Some(sh)) if sw.is_finite() && sh.is_finite() && sw > 0.0 && sh > 0.0 => {
                let min_dim = sw.min(sh);
                ((sz * min_dim / sw) as f32, (sz * min_dim / sh) as f32)
            }
            _ => (sz as f32, sz as f32),
        };
        let top_left_cy = (1.0 - cy) as f32;
        let Ok(rect) = RegionRect::from_mwg_area(cx as f32, top_left_cy, w_norm, h_norm) else {
            continue;
        };
        let display_name = name_opt
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let puuid = puuid_opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (subject, provenance) = if let Some(ref dn) = display_name {
            let pid = PersonId::from_seed(puuid.unwrap_or(dn.as_str()));
            let ev = make_event(
                clock,
                now_ms,
                CatalogOp::UpsertPerson {
                    person_id: pid.clone(),
                    display_name: Some(dn.clone()),
                    cover_region: None,
                    hidden: None,
                },
            )?;
            state.apply_event(&ev)?;
            (
                RegionSubject::Named(pid),
                TagProvenance::Human {
                    actor_id: actor_id.clone(),
                },
            )
        } else if let Some(u) = puuid
            && let Ok(cid) = ClusterId::parse(&format!("ap_person_{u}"))
        {
            (
                RegionSubject::Cluster(cid),
                TagProvenance::Auto {
                    model: "apple-photos-vision".to_owned(),
                    model_version: "v1".to_owned(),
                    confidence: 1.0,
                },
            )
        } else {
            (
                RegionSubject::Unassigned,
                TagProvenance::Auto {
                    model: "apple-photos-vision".to_owned(),
                    model_version: "v1".to_owned(),
                    confidence: 1.0,
                },
            )
        };
        let region = FaceRegion {
            id: RegionId::parse(&format!("ap_face_{face_pk}"))?,
            rect,
            kind: RegionKind::Face,
            subject,
            display_name,
            provenance,
            detector_landmarks: None,
        };
        let ev = make_event(
            clock,
            now_ms,
            CatalogOp::UpsertFaceRegion { asset_id, region },
        )?;
        state.apply_event(&ev)?;
    }

    Ok(())
}

fn export_apple_photos_bundle(
    catalog: &CatalogState,
    dir: Option<&Path>,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let _ = export_assets_to_xmp_dir(
        catalog,
        dir,
        opts,
        false,
        |asset, _sidecar, rep| {
            if asset.metadata.rating.as_i8() > 0 || asset.metadata.color_label.is_some() {
                rep.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Approximate,
                    field: "apple_photos:stars_labels".to_owned(),
                    asset_id: Some(asset.id),
                    path: None,
                    message: "Apple Photos has no native 1-5 stars or color labels; mapped Rating>=4 -> isFavorite and preserved exact values in .xmp sidecar".to_owned(),
                });
            }
            Ok(())
        },
        report,
    )?;

    let assets = catalog.active_assets();
    let mut manifest_assets = Vec::with_capacity(assets.len());
    let mut id_to_rel: BTreeMap<AssetKey, String> = BTreeMap::new();

    // Detect stem collisions across assets with .aae payloads so `{stem}.aae` never overwrites another paired file.
    let mut aae_stem_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut rel_cache: Vec<RelPath> = Vec::with_capacity(assets.len());
    for asset in &assets {
        let rel = asset_export_rel_path(asset)?;
        let master = asset
            .variants
            .values()
            .find(|v| v.is_master)
            .or_else(|| asset.variants.values().next());
        if master
            .and_then(|v| v.foreign_passthrough.get(PASSTHROUGH_APPLE_AAE_KEY))
            .is_some()
        {
            let (stem, _) = rel.stem_and_ext();
            let p_dir = rel.parent_dir();
            let sep = if p_dir.is_empty() { "" } else { "/" };
            let stem_key = format!("{p_dir}{sep}{stem}");
            *aae_stem_counts.entry(stem_key).or_insert(0) += 1;
        }
        rel_cache.push(rel);
    }
    let mut used_aae_paths: BTreeSet<String> = BTreeSet::new();

    for (asset, rel) in assets.iter().zip(rel_cache) {
        id_to_rel.insert(AssetKey(asset.id), rel.to_string());
        let is_hidden = asset.metadata.flag == Flag::Reject;
        let is_favorite =
            !is_hidden && (asset.metadata.flag == Flag::Pick || asset.metadata.rating.as_i8() >= 4);

        let master = asset
            .variants
            .values()
            .find(|v| v.is_master)
            .or_else(|| asset.variants.values().next());
        let mut aae_path = None;
        if let Some(aae_xml) =
            master.and_then(|v| v.foreign_passthrough.get(PASSTHROUGH_APPLE_AAE_KEY))
        {
            let (stem, _) = rel.stem_and_ext();
            let p_dir = rel.parent_dir();
            let sep = if p_dir.is_empty() { "" } else { "/" };
            let stem_key = format!("{p_dir}{sep}{stem}");
            let mut aae_rel = if aae_stem_counts.get(&stem_key).copied().unwrap_or(0) > 1 {
                format!("{p_dir}{sep}{}.aae", rel.file_name())
            } else {
                format!("{stem_key}.aae")
            };
            if !used_aae_paths.insert(aae_rel.clone()) {
                let mut idx = 1usize;
                loop {
                    let cand = format!("{p_dir}{sep}{}_{idx}.aae", rel.file_name());
                    idx += 1;
                    if used_aae_paths.insert(cand.clone()) {
                        aae_rel = cand;
                        break;
                    }
                }
            }
            if !opts.dry_run
                && let Some(root) = dir
            {
                write_atomic(&root.join(&aae_rel), aae_xml.as_bytes())?;
            }
            aae_path = Some(aae_rel);
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "apple_photos:aae".to_owned(),
                asset_id: Some(asset.id),
                path: Some(rel.to_string()),
                message: "exported preserved .aae adjustment envelope verbatim".to_owned(),
            });
        }

        let (pair_id, pair_kind) = match &asset.pair_key {
            Some(pk) => (
                pk.group_id.clone(),
                Some(match pk.kind {
                    PairKind::LivePhoto => "live_photo".to_owned(),
                    PairKind::Burst => "burst".to_owned(),
                    PairKind::RawJpeg => "raw_plus_jpeg".to_owned(),
                    PairKind::Bracket => "bracket".to_owned(),
                }),
            ),
            None => (None, None),
        };

        manifest_assets.push(ApplePhotosManifestAsset {
            rel_path: rel.to_string(),
            uuid: None,
            blake3: Some(asset.id.to_hex()),
            is_favorite,
            is_hidden,
            title: asset.metadata.title.clone(),
            description: asset.metadata.description.clone(),
            capture_time: asset.metadata.capture_time.clone(),
            gps: asset.metadata.gps,
            keywords: asset
                .metadata
                .tags
                .iter()
                .map(ToString::to_string)
                .collect(),
            pair_id,
            pair_kind,
            aae_path,
        });
    }

    let mut manifest_albums = Vec::new();
    for col in catalog.active_collections() {
        let is_folder = matches!(col.kind, CollectionKind::Container)
            || matches!(
                col.role,
                CollectionRole::Set | CollectionRole::Project | CollectionRole::Group
            );
        let asset_refs = match &col.kind {
            CollectionKind::Static { items } => items
                .iter()
                .filter_map(|vr| id_to_rel.get(&AssetKey(vr.asset_id)).cloned())
                .collect(),
            CollectionKind::Smart { .. } => catalog
                .evaluate_smart_collection(&col.id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|a| id_to_rel.get(&AssetKey(a.id)).cloned())
                .collect(),
            CollectionKind::Container => Vec::new(),
        };
        manifest_albums.push(ApplePhotosManifestAlbum {
            id: col.id.to_string(),
            title: col.name,
            parent_id: col.parent_id.map(|p| p.to_string()),
            is_folder,
            asset_refs,
        });
    }

    let manifest = ApplePhotosManifest {
        schema_version: 1,
        albums: manifest_albums,
        assets: manifest_assets,
    };
    let json = serde_json::to_string_pretty(&manifest)?;
    if !opts.dry_run
        && let Some(root) = dir
    {
        write_atomic(&root.join(APPLE_PHOTOS_MANIFEST_NAME), json.as_bytes())?;
    }

    Ok(())
}
