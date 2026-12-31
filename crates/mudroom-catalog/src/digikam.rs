use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use roxmltree::{Document, ParsingOptions};
use rusqlite::{Connection, params};

use crate::{
    adapter::{
        CatalogExporter, CatalogImporter, ConversionDirection, ConversionReport, ExportOptions,
        ExportTarget, FidelityTier, FieldDiagnostic, FolderCollectionPolicy, ImportOptions,
        ImportOutput, ImportSource,
    },
    common::{
        ImportedAssetInfo, apply_sidecar_to_state, asset_export_rel_path, collect_xmp_files_in_dir,
        dir_endpoint_uri, existing_or_master_variant, export_assets_to_xmp_dir,
        extract_foreign_child_rdf_list, find_foreign_child_xml, foreign_scalar_value,
        hash_file_blake3, load_best_sidecar_for_asset, make_event, mark_asset_surrogate,
        non_empty_parent, normalize_color_label_for_policy, now_unix_ms, offline_surrogate_id,
        open_sqlite_readonly, probe_xmp_paired_media, remove_foreign_attr, remove_foreign_children,
        sanitize_rel_path, sqlite_table_columns, sqlite_table_exists, upsert_foreign_attr,
        wrap_foreign_child_xml, write_sqlite_copy_verified,
    },
    crdt::{CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result, read_limited_string},
    model::{
        Asset, AssetKey, CollectionId, CollectionRole, ColorLabel, Flag, GpsCoords,
        LocationBinding, Orientation, Rating, TagPath, VariantRef,
    },
    xmp::{DEFAULT_MAX_XMP_BYTES, SidecarNaming, XmpSidecar, escape_xml_text},
};

/// digiKam XMP namespace (`digiKam:`).
pub const NS_DIGIKAM: &str = "http://www.digikam.org/ns/1.0/";
/// MWG Regions XMP namespace (`mwg-rs:`).
pub const NS_MWG_RS: &str = "http://www.metadataworkinggroup.com/schemas/regions/";

const PASSTHROUGH_DK_PICK_KEY: &str = "digikam_pick_label";
const PASSTHROUGH_DK_COLOR_KEY: &str = "digikam_color_label";
const PASSTHROUGH_DK_HISTORY_KEY: &str = "digikam_image_history";
const PASSTHROUGH_DK_INTERNAL_TAGS_KEY: &str = "digikam_internal_tags";

/// Bidirectional adapter for **digiKam** (`digikam4.db` SQLite + `<file>.<ext>.xmp` / `<stem>.xmp`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DigiKamAdapter;

/// Maps a digiKam `ColorLabel` integer (`0..=9`) to [`ColorLabel`].
pub fn digikam_color_from_code(code: i64) -> Option<ColorLabel> {
    let name = match code {
        1 => "Red",
        2 => "Orange",
        3 => "Yellow",
        4 => "Green",
        5 => "Blue",
        6 => "Magenta",
        7 => "Gray",
        8 => "Black",
        9 => "White",
        _ => return None,
    };
    ColorLabel::parse(name).ok()
}

/// Maps a [`ColorLabel`] to digiKam's `ColorLabel` integer (`0..=9`).
pub fn digikam_code_from_color(label: &ColorLabel) -> Option<u8> {
    match label.canonical_key().as_str() {
        "none" => Some(0),
        "red" => Some(1),
        "orange" => Some(2),
        "yellow" => Some(3),
        "green" => Some(4),
        "blue" => Some(5),
        "magenta" | "purple" | "pink" => Some(6),
        "gray" | "grey" => Some(7),
        "black" => Some(8),
        "white" => Some(9),
        _ => None,
    }
}

/// Maps digiKam `PickLabel` (`0..=3`: `0=none`, `1=rejected`, `2=pending`, `3=accepted`) to `(Flag, is_pending)`.
pub const fn digikam_pick_from_code(code: i64) -> (Flag, bool) {
    match code {
        1 => (Flag::Reject, false),
        2 => (Flag::None, true),
        3 => (Flag::Pick, false),
        _ => (Flag::None, false),
    }
}

/// Maps canonical [`Flag`] + optional preserved `digiKam:PickLabel` to digiKam's `0..=3` code.
pub fn digikam_code_from_flag(flag: Flag, preserved_pick: Option<&str>) -> u8 {
    match flag {
        Flag::Reject => 1,
        Flag::Pick => 3,
        Flag::None if preserved_pick == Some("2") => 2,
        Flag::None => 0,
    }
}

fn is_digikam_internal_tag_str(raw: &str) -> bool {
    raw.starts_with("_Digikam_Internal_Tags_")
        || raw.starts_with("Color Label ")
        || raw.starts_with("Pick Label ")
}

fn render_digikam_tags_list_xml(tags: &BTreeSet<TagPath>) -> String {
    let mut out = String::from("<digiKam:TagsList><rdf:Seq>");
    for tag in tags {
        out.push_str("<rdf:li>");
        out.push_str(&escape_xml_text(&tag.to_slash_hierarchy()));
        out.push_str("</rdf:li>");
    }
    out.push_str("</rdf:Seq></digiKam:TagsList>");
    out
}

impl CatalogImporter for DigiKamAdapter {
    fn format_id(&self) -> &'static str {
        "digikam"
    }

    fn import(&self, source: &ImportSource, opts: &ImportOptions) -> Result<ImportOutput> {
        let mut report = ConversionReport::new(
            CatalogImporter::format_id(self),
            ConversionDirection::Import,
            false,
        );
        report.attach_policy(&opts.policy);

        match source {
            ImportSource::Sidecars(pairs) => {
                let items = pairs
                    .iter()
                    .map(|(rel, xml)| (rel.clone(), xml.clone(), None, None))
                    .collect();
                import_digikam_sidecars(items, opts, &mut report)
            }
            ImportSource::Bytes { name, data } => {
                let xml = std::str::from_utf8(data).map_err(|e| {
                    CatalogError::InvalidXmp(format!("digiKam XMP must be UTF-8: {e}"))
                })?;
                let rel = sanitize_rel_path(name)?;
                import_digikam_sidecars(vec![(rel, xml.to_owned(), None, None)], opts, &mut report)
            }
            ImportSource::Path(path) => {
                if !path.exists() {
                    return Err(CatalogError::NotFound(format!(
                        "digiKam source '{}' does not exist",
                        path.display()
                    )));
                }
                if path.is_file() {
                    if is_sqlite_db_path(path) {
                        import_digikam_db(path, opts, &mut report)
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
                        import_digikam_sidecars(
                            vec![(rel, xml, Some(path.clone()), Some(ep))],
                            opts,
                            &mut report,
                        )
                    } else {
                        Err(CatalogError::invalid_field(
                            "source",
                            format!(
                                "unsupported digiKam file '{}'; expected digikam4.db or .xmp",
                                path.display()
                            ),
                        ))
                    }
                } else {
                    let db_path = path.join("digikam4.db");
                    if db_path.is_file() {
                        import_digikam_db(&db_path, opts, &mut report)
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
                        import_digikam_sidecars(items, opts, &mut report)
                    }
                }
            }
            ImportSource::Uri(_) => Err(CatalogError::invalid_field(
                "source",
                "digikam adapter expects a local Path, Sidecars, or Bytes source",
            )),
        }
    }
}

impl CatalogExporter for DigiKamAdapter {
    fn format_id(&self) -> &'static str {
        "digikam"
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
                export_digikam_dir(catalog, None, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(path) if is_sqlite_db_path(path) => {
                if !opts.allow_db_copy_write && !dry_run {
                    return Err(CatalogError::Conflict(
                        "direct digiKam SQLite export requires ExportOptions::allow_db_copy_write = true (preview with --dry-run first)".to_owned(),
                    ));
                }
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_digikam_db_copy(catalog, path, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(dir) => {
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_digikam_dir(catalog, Some(dir), &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Uri(_) => Err(CatalogError::invalid_field(
                "target",
                "digikam adapter expects a local Path or DryRun target",
            )),
        }
    }
}

fn is_sqlite_db_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "db" | "sqlite" | "sqlite3"))
}

struct DkApplyCtx<'a> {
    state: &'a mut CatalogState,
    clock: &'a mut HlcClock,
    now_ms: i64,
    opts: &'a ImportOptions,
    report: &'a mut ConversionReport,
}

fn apply_digikam_sidecar_fields(
    ctx: &mut DkApplyCtx<'_>,
    asset_id: AssetId,
    path_ctx: &str,
    sidecar: &XmpSidecar,
) -> Result<()> {
    let mut variant = existing_or_master_variant(ctx.state, asset_id);

    // 1. digiKam:TagsList (`A/B/C` -> `A|B|C`)
    let mut internal_tags = Vec::new();
    for raw_tag in extract_foreign_child_rdf_list(sidecar, NS_DIGIKAM, "TagsList") {
        let trimmed = raw_tag.trim().trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if is_digikam_internal_tag_str(trimmed) {
            internal_tags.push(trimmed.to_owned());
            continue;
        }
        if let Ok(tp) = TagPath::from_slash_hierarchy(trimmed) {
            let ev = make_event(
                ctx.clock,
                ctx.now_ms,
                CatalogOp::AddTag { asset_id, tag: tp },
            )?;
            ctx.state.apply_event(&ev)?;
        }
    }
    if !internal_tags.is_empty() {
        variant.foreign_passthrough.insert(
            PASSTHROUGH_DK_INTERNAL_TAGS_KEY.to_owned(),
            serde_json::to_string(&internal_tags)?,
        );
    }

    // 2. digiKam:ColorLabel (`0..=9`)
    if let Some(raw_color) = foreign_scalar_value(sidecar, NS_DIGIKAM, "ColorLabel")
        && let Ok(code) = raw_color.trim().parse::<i64>()
    {
        variant
            .foreign_passthrough
            .insert(PASSTHROUGH_DK_COLOR_KEY.to_owned(), code.to_string());
        if let Some(lbl) = digikam_color_from_code(code) {
            let norm = normalize_color_label_for_policy(
                lbl.as_str(),
                ctx.opts.policy.color_labels,
                false,
                ctx.report,
                Some(asset_id),
                "digiKam:ColorLabel",
            )?;
            let ev = make_event(
                ctx.clock,
                ctx.now_ms,
                CatalogOp::SetColorLabel {
                    asset_id,
                    label: norm,
                },
            )?;
            ctx.state.apply_event(&ev)?;
        }
    }

    // 3. digiKam:PickLabel (`0..=3`: `0=none`, `1=rejected`, `2=pending`, `3=accepted`)
    if let Some(raw_pick) = foreign_scalar_value(sidecar, NS_DIGIKAM, "PickLabel")
        && let Ok(code) = raw_pick.trim().parse::<i64>()
    {
        variant
            .foreign_passthrough
            .insert(PASSTHROUGH_DK_PICK_KEY.to_owned(), code.to_string());
        let (flag, is_pending) = digikam_pick_from_code(code);
        if is_pending {
            ctx.report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "digiKam:PickLabel".to_owned(),
                asset_id: Some(asset_id),
                path: Some(path_ctx.to_owned()),
                message: "digiKam:PickLabel=2 (pending) mapped to Flag::None in canonical 3-state Flag while preserved losslessly in digiKam:PickLabel passthrough".to_owned(),
            });
        }
        if flag != Flag::None {
            let ev = make_event(ctx.clock, ctx.now_ms, CatalogOp::SetFlag { asset_id, flag })?;
            ctx.state.apply_event(&ev)?;
        }
    }

    // 4. Verbatim digiKam:ImageHistory & mwg-rs:Regions passthrough
    if let Some(hist_xml) = find_foreign_child_xml(sidecar, NS_DIGIKAM, "ImageHistory")
        .or_else(|| find_foreign_child_xml(sidecar, NS_DIGIKAM, "history"))
    {
        variant
            .foreign_passthrough
            .insert(PASSTHROUGH_DK_HISTORY_KEY.to_owned(), hist_xml.to_owned());
        ctx.report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "digiKam:ImageHistory".to_owned(),
            asset_id: Some(asset_id),
            path: Some(path_ctx.to_owned()),
            message: "preserved digiKam:ImageHistory verbatim".to_owned(),
        });
    } else if let Some(hist_attr) = foreign_scalar_value(sidecar, NS_DIGIKAM, "ImageHistory") {
        variant
            .foreign_passthrough
            .insert(PASSTHROUGH_DK_HISTORY_KEY.to_owned(), hist_attr);
        ctx.report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "digiKam:ImageHistory".to_owned(),
            asset_id: Some(asset_id),
            path: Some(path_ctx.to_owned()),
            message: "preserved digiKam:ImageHistory verbatim".to_owned(),
        });
    }

    if find_foreign_child_xml(sidecar, NS_MWG_RS, "Regions").is_some() {
        ctx.report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "mwg-rs:Regions".to_owned(),
            asset_id: Some(asset_id),
            path: Some(path_ctx.to_owned()),
            message: "preserved mwg-rs:Regions face/region rectangles verbatim".to_owned(),
        });
    }

    if !variant.foreign_passthrough.is_empty() {
        let ev = make_event(
            ctx.clock,
            ctx.now_ms,
            CatalogOp::UpsertVariant {
                asset_id,
                variant,
                base_revs: Vec::new(),
            },
        )?;
        ctx.state.apply_event(&ev)?;
    }

    Ok(())
}

fn import_digikam_sidecars(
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
            (None, None) => {
                let id = offline_surrogate_id("digikam", media_rel.as_str());
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "mudroom:Blake3".to_owned(),
                    asset_id: Some(id),
                    path: Some(rel.to_string()),
                    message: "no physical media or mudroom:Blake3; assigned deterministic offline surrogate ID".to_owned(),
                });
                (id, true)
            }
        };

        let location = endpoint_uri.map(|ep| LocationBinding {
            endpoint_uri: ep,
            rel_path: media_rel,
            role: crate::model::LocationRole::Original,
            present: media_present,
            byte_len,
            mtime_ns: None,
            sidecar_path: Some(rel.clone()),
            sidecar_blake3: Some(AssetId(blake3::hash(xml.as_bytes()))),
        });

        let is_new = !state.assets.contains_key(&AssetKey(asset_id));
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
        let mut ctx = DkApplyCtx {
            state: &mut state,
            clock: &mut clock,
            now_ms,
            opts,
            report,
        };
        apply_digikam_sidecar_fields(&mut ctx, asset_id, rel.as_str(), &sidecar)?;
        report.assets_processed += 1;
        if is_new {
            report.assets_created += 1;
        } else {
            report.assets_updated += 1;
        }
    }

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

#[derive(Debug, Clone)]
struct DkAlbumRoot {
    specific_path: String,
    label: Option<String>,
}

#[derive(Debug, Clone)]
struct DkAlbum {
    id: i64,
    album_root: i64,
    relative_path: String,
    caption: Option<String>,
}

#[derive(Debug, Clone)]
struct DkImage {
    id: i64,
    album: i64,
    name: String,
    file_size: Option<i64>,
    unique_hash: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct DkImageInfo {
    rating: Option<i64>,
    creation_date: Option<String>,
    orientation: Option<i64>,
}

#[derive(Debug, Clone, Default)]
struct DkImageMeta {
    make: Option<String>,
    model: Option<String>,
    lens: Option<String>,
}

#[derive(Debug, Clone)]
struct DkTag {
    pid: Option<i64>,
    name: String,
}

fn import_digikam_db(
    db_path: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let (conn, _guard) = open_sqlite_readonly(db_path, opts.ignore_locks, report)?;
    if !sqlite_table_exists(&conn, "Images") || !sqlite_table_exists(&conn, "Albums") {
        return Err(CatalogError::invalid_field(
            "digikam",
            format!(
                "'{}' is missing required digiKam tables (Images / Albums)",
                db_path.display()
            ),
        ));
    }

    let db_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let roots = load_dk_album_roots(&conn)?;
    let albums = load_dk_albums(&conn)?;
    let images = load_dk_images(&conn)?;
    let info_map = load_dk_image_info(&conn)?;
    let meta_map = load_dk_image_meta(&conn)?;
    let comments_map = load_dk_comments(&conn)?;
    let copyright_map = load_dk_copyright(&conn)?;
    let pos_map = load_dk_positions(&conn)?;
    let tags = load_dk_tags(&conn)?;
    let image_tags = load_dk_image_tags(&conn)?;
    let history_map = load_dk_image_history(&conn)?;

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    let mut album_items: BTreeMap<i64, Vec<VariantRef>> = BTreeMap::new();

    for img in images {
        let Some(album) = albums.get(&img.album) else {
            continue;
        };
        let root = roots.get(&album.album_root);
        let root_disk = root.and_then(|r| resolve_dk_root_dir(db_dir, &r.specific_path));
        let ep_dir = root_disk.clone().unwrap_or_else(|| {
            let label = root
                .and_then(|r| r.label.as_deref())
                .filter(|s| !s.is_empty())
                .unwrap_or("digikam-root");
            db_dir.join(label)
        });
        let endpoint_uri = dir_endpoint_uri(&ep_dir)?;

        let album_rel = album.relative_path.trim_matches('/');
        let combined_rel = if album_rel.is_empty() {
            img.name.clone()
        } else {
            format!("{album_rel}/{}", img.name)
        };
        let rel_path = sanitize_rel_path(&combined_rel)?;
        let media_disk = root_disk.as_ref().map(|d| d.join(rel_path.as_str()));

        let (present, byte_len, physical_id) = match media_disk.as_ref().filter(|p| p.is_file()) {
            Some(p) => {
                let (id, len) = hash_file_blake3(p)?;
                (true, Some(len), Some(id))
            }
            None => (
                false,
                img.file_size.and_then(|v| u64::try_from(v).ok()),
                None,
            ),
        };

        let sidecar_xmp = match media_disk.as_deref().and_then(|p| p.parent()) {
            Some(parent_dir) => load_best_sidecar_for_asset(
                parent_dir,
                &rel_path,
                physical_id,
                &opts.policy,
                report,
            )?,
            None => None,
        };

        let (asset_id, is_surrogate) = match (
            physical_id,
            sidecar_xmp.as_ref().and_then(|(_, s)| s.asset_id),
        ) {
            (Some(id), _) => (id, false),
            (None, Some(id)) => (id, false),
            (None, None) => {
                let key = img
                    .unique_hash
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|h| format!("{h}:{rel_path}"))
                    .unwrap_or_else(|| rel_path.to_string());
                let id = offline_surrogate_id("digikam", &key);
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "mudroom:Blake3".to_owned(),
                    asset_id: Some(id),
                    path: Some(rel_path.to_string()),
                    message: "original media offline on disk; assigned deterministic offline surrogate ID".to_owned(),
                });
                (id, true)
            }
        };

        let (_, ext) = rel_path.stem_and_ext();
        let format = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
        let location = LocationBinding {
            endpoint_uri,
            rel_path: rel_path.clone(),
            role: crate::model::LocationRole::Original,
            present,
            byte_len,
            mtime_ns: None,
            sidecar_path: sidecar_xmp.as_ref().map(|(r, _)| r.clone()),
            sidecar_blake3: None,
        };

        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertAsset {
                asset_id,
                byte_len,
                format,
                pair_key: None,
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
                binding: location.clone(),
            },
        )?;
        state.apply_event(&ev)?;

        // Merge XMP first if present so DB fields can complement it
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
                    location: Some(location),
                },
                sc,
            )?;
            let mut ctx = DkApplyCtx {
                state: &mut state,
                clock: &mut clock,
                now_ms,
                opts,
                report,
            };
            apply_digikam_sidecar_fields(&mut ctx, asset_id, rel_path.as_str(), sc)?;
        }

        // Apply DB rating (`-1` = unrated in digiKam DB, `0..=5` = stars) / capture info / comments / copyright / GPS
        let info = info_map.get(&img.id).cloned().unwrap_or_default();
        let meta = meta_map.get(&img.id).cloned().unwrap_or_default();
        if let Some(r_val) = info.rating
            && (0..=5).contains(&r_val)
            && let Ok(v) = i8::try_from(r_val)
            && let Ok(r) = Rating::new(v)
            && r != Rating::UNRATED
        {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetRating {
                    asset_id,
                    rating: r,
                },
            )?;
            state.apply_event(&ev)?;
        }

        let sc_meta = sidecar_xmp.as_ref().map(|(_, s)| &s.metadata);
        let capture_time = info
            .creation_date
            .or_else(|| sc_meta.and_then(|m| m.capture_time.clone()));
        let camera_make = meta
            .make
            .or_else(|| sc_meta.and_then(|m| m.camera_make.clone()));
        let camera_model = meta
            .model
            .or_else(|| sc_meta.and_then(|m| m.camera_model.clone()));
        let lens = meta.lens.or_else(|| sc_meta.and_then(|m| m.lens.clone()));
        let orientation = info
            .orientation
            .and_then(|o| u8::try_from(o).ok())
            .and_then(|o| Orientation::new(o).ok())
            .or_else(|| sc_meta.and_then(|m| m.orientation));
        let gps = pos_map
            .get(&img.id)
            .copied()
            .or_else(|| sc_meta.and_then(|m| m.gps));
        if capture_time.is_some()
            || camera_make.is_some()
            || camera_model.is_some()
            || lens.is_some()
            || orientation.is_some()
            || gps.is_some()
        {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetCaptureInfo {
                    asset_id,
                    capture_time,
                    camera_make,
                    camera_model,
                    lens,
                    orientation,
                    gps,
                },
            )?;
            state.apply_event(&ev)?;
        }

        if let Some(comments) = comments_map.get(&img.id) {
            if let Some(t) = &comments.title {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetTitle {
                        asset_id,
                        title: Some(t.clone()),
                    },
                )?;
                state.apply_event(&ev)?;
            }
            if let Some(d) = &comments.description {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetDescription {
                        asset_id,
                        description: Some(d.clone()),
                    },
                )?;
                state.apply_event(&ev)?;
            }
        }
        if let Some(cp) = copyright_map.get(&img.id) {
            if !cp.creator.is_empty() {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetCreator {
                        asset_id,
                        creator: cp.creator.clone(),
                    },
                )?;
                state.apply_event(&ev)?;
            }
            if let Some(r) = &cp.rights {
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::SetRights {
                        asset_id,
                        rights: Some(r.clone()),
                    },
                )?;
                state.apply_event(&ev)?;
            }
        }

        // Resolve hierarchical tags + synthetic digiKam label tags from `Tags` / `ImageTags`
        let mut variant = existing_or_master_variant(&state, asset_id);
        let mut changed_variant = false;
        if let Some(tids) = image_tags.get(&img.id) {
            for tid in tids {
                if let Some(path_str) = resolve_dk_tag_path(*tid, &tags) {
                    if let Some(color_name) =
                        path_str.strip_prefix("_Digikam_Internal_Tags_|Color Label ")
                    {
                        if let Ok(lbl) = ColorLabel::parse(color_name)
                            && let Some(code) = digikam_code_from_color(&lbl)
                        {
                            variant
                                .foreign_passthrough
                                .insert(PASSTHROUGH_DK_COLOR_KEY.to_owned(), code.to_string());
                            changed_variant = true;
                            let norm = normalize_color_label_for_policy(
                                lbl.as_str(),
                                opts.policy.color_labels,
                                false,
                                report,
                                Some(asset_id),
                                "digiKam:ColorLabel",
                            )?;
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::SetColorLabel {
                                    asset_id,
                                    label: norm,
                                },
                            )?;
                            state.apply_event(&ev)?;
                        }
                    } else if let Some(pick_name) =
                        path_str.strip_prefix("_Digikam_Internal_Tags_|Pick Label ")
                    {
                        let code = match pick_name.trim().to_ascii_lowercase().as_str() {
                            "rejected" => 1,
                            "pending" => 2,
                            "accepted" => 3,
                            _ => 0,
                        };
                        variant
                            .foreign_passthrough
                            .insert(PASSTHROUGH_DK_PICK_KEY.to_owned(), code.to_string());
                        changed_variant = true;
                        let (flag, is_pending) = digikam_pick_from_code(code);
                        if is_pending {
                            report.push_diagnostic(FieldDiagnostic {
                                tier: FidelityTier::Approximate,
                                field: "digiKam:PickLabel".to_owned(),
                                asset_id: Some(asset_id),
                                path: Some(rel_path.to_string()),
                                message: "digiKam PickLabel=2 (pending) mapped to Flag::None while preserved in passthrough".to_owned(),
                            });
                        }
                        if flag != Flag::None {
                            let ev = make_event(
                                &mut clock,
                                now_ms,
                                CatalogOp::SetFlag { asset_id, flag },
                            )?;
                            state.apply_event(&ev)?;
                        }
                    } else if !is_digikam_internal_tag_str(&path_str)
                        && let Ok(tp) = TagPath::parse(&path_str)
                    {
                        let ev = make_event(
                            &mut clock,
                            now_ms,
                            CatalogOp::AddTag { asset_id, tag: tp },
                        )?;
                        state.apply_event(&ev)?;
                    }
                }
            }
        }

        if let Some(hist) = history_map.get(&img.id)
            && !hist.trim().is_empty()
        {
            variant
                .foreign_passthrough
                .insert(PASSTHROUGH_DK_HISTORY_KEY.to_owned(), hist.clone());
            changed_variant = true;
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "digiKam:ImageHistory".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "preserved digiKam ImageHistory XML verbatim".to_owned(),
            });
        }

        if changed_variant {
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

        album_items
            .entry(img.album)
            .or_default()
            .push(VariantRef::master(asset_id));

        report.assets_processed += 1;
        report.assets_created += 1;
    }

    if opts.policy.folders_vs_collections == FolderCollectionPolicy::MirrorFoldersAsCollections {
        for (idx, (album_id, items)) in album_items.into_iter().enumerate() {
            let name = albums
                .get(&album_id)
                .and_then(|a| {
                    a.caption.as_deref().filter(|s| !s.is_empty()).or_else(|| {
                        a.relative_path
                            .trim_matches('/')
                            .rsplit('/')
                            .next()
                            .filter(|s| !s.is_empty())
                    })
                })
                .unwrap_or("Album")
                .to_owned();
            let cid = CollectionId::parse(&format!("dk-album-{album_id}"))?;
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertCollection {
                    id: cid.clone(),
                    name,
                    parent_id: None,
                    role: CollectionRole::Album,
                    sort_order: idx as i64,
                    smart_query: None,
                },
            )?;
            state.apply_event(&ev)?;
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
            report.collections_processed += 1;
        }
    }

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn resolve_dk_root_dir(db_dir: &Path, specific_path: &str) -> Option<PathBuf> {
    let trimmed = specific_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() && p.is_dir() {
        return Some(p);
    }
    let rel = db_dir.join(trimmed.trim_start_matches('/'));
    if rel.is_dir() {
        return Some(rel);
    }
    None
}

fn load_dk_album_roots(conn: &Connection) -> Result<BTreeMap<i64, DkAlbumRoot>> {
    let mut out = BTreeMap::new();
    if !sqlite_table_exists(conn, "AlbumRoots") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT id, label, specificPath FROM AlbumRoots")
        .map_err(|e| CatalogError::Io(format!("query AlbumRoots: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                DkAlbumRoot {
                    label: row.get(1)?,
                    specific_path: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                },
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, root) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.insert(id, root);
    }
    Ok(out)
}

fn load_dk_albums(conn: &Connection) -> Result<BTreeMap<i64, DkAlbum>> {
    let mut out = BTreeMap::new();
    let cols = sqlite_table_columns(conn, "Albums");
    let sel_caption = if cols.contains("caption") {
        "caption"
    } else {
        "NULL"
    };
    let sql = format!("SELECT id, albumRoot, relativePath, {sel_caption} FROM Albums");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query Albums: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(DkAlbum {
                id: row.get(0)?,
                album_root: row.get(1)?,
                relative_path: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                caption: row.get(3)?,
            })
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let a = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.insert(a.id, a);
    }
    Ok(out)
}

fn load_dk_images(conn: &Connection) -> Result<Vec<DkImage>> {
    let cols = sqlite_table_columns(conn, "Images");
    let sel_size = if cols.contains("fileSize") {
        "fileSize"
    } else {
        "NULL"
    };
    let sel_hash = if cols.contains("uniqueHash") {
        "uniqueHash"
    } else {
        "NULL"
    };
    let sql = format!("SELECT id, album, name, {sel_size}, {sel_hash} FROM Images ORDER BY id ASC");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query Images: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(DkImage {
                id: row.get(0)?,
                album: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                name: row.get(2)?,
                file_size: row.get(3)?,
                unique_hash: row.get(4)?,
            })
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| CatalogError::Io(e.to_string()))?);
    }
    Ok(out)
}

fn load_dk_image_info(conn: &Connection) -> Result<BTreeMap<i64, DkImageInfo>> {
    let mut out = BTreeMap::new();
    if !sqlite_table_exists(conn, "ImageInformation") {
        return Ok(out);
    }
    let cols = sqlite_table_columns(conn, "ImageInformation");
    let sel_r = if cols.contains("rating") {
        "rating"
    } else {
        "NULL"
    };
    let sel_dt = if cols.contains("creationDate") {
        "creationDate"
    } else {
        "NULL"
    };
    let sel_ori = if cols.contains("orientation") {
        "orientation"
    } else {
        "NULL"
    };
    let sql = format!("SELECT imageid, {sel_r}, {sel_dt}, {sel_ori} FROM ImageInformation");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ImageInformation: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                DkImageInfo {
                    rating: row.get(1)?,
                    creation_date: row.get(2)?,
                    orientation: row.get(3)?,
                },
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, info) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.insert(id, info);
    }
    Ok(out)
}

fn load_dk_image_meta(conn: &Connection) -> Result<BTreeMap<i64, DkImageMeta>> {
    let mut out = BTreeMap::new();
    if !sqlite_table_exists(conn, "ImageMetadata") {
        return Ok(out);
    }
    let cols = sqlite_table_columns(conn, "ImageMetadata");
    let sel_make = if cols.contains("make") {
        "make"
    } else {
        "NULL"
    };
    let sel_model = if cols.contains("model") {
        "model"
    } else {
        "NULL"
    };
    let sel_lens = if cols.contains("lens") {
        "lens"
    } else {
        "NULL"
    };
    let sql = format!("SELECT imageid, {sel_make}, {sel_model}, {sel_lens} FROM ImageMetadata");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ImageMetadata: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                DkImageMeta {
                    make: row.get(1)?,
                    model: row.get(2)?,
                    lens: row.get(3)?,
                },
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, meta) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.insert(id, meta);
    }
    Ok(out)
}

#[derive(Debug, Default)]
struct DkCommentText {
    title: Option<String>,
    description: Option<String>,
}

fn load_dk_comments(conn: &Connection) -> Result<BTreeMap<i64, DkCommentText>> {
    let mut out: BTreeMap<i64, DkCommentText> = BTreeMap::new();
    if !sqlite_table_exists(conn, "ImageComments") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT imageid, type, comment FROM ImageComments")
        .map_err(|e| CatalogError::Io(format!("query ImageComments: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, kind, text) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        let Some(txt) = text.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let entry = out.entry(id).or_default();
        // digiKam ImageComments type: 1 = Comment/Description, 2 = Headline, 3 = Title
        match kind {
            3 => entry.title = Some(txt),
            1 => entry.description = Some(txt),
            _ => {}
        }
    }
    Ok(out)
}

#[derive(Debug, Default)]
struct DkCopyrightText {
    creator: Vec<String>,
    rights: Option<String>,
}

fn load_dk_copyright(conn: &Connection) -> Result<BTreeMap<i64, DkCopyrightText>> {
    let mut out: BTreeMap<i64, DkCopyrightText> = BTreeMap::new();
    if !sqlite_table_exists(conn, "ImageCopyright") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT imageid, property, value FROM ImageCopyright")
        .map_err(|e| CatalogError::Io(format!("query ImageCopyright: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, prop, val) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        let Some(v) = val.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let entry = out.entry(id).or_default();
        match prop.as_str() {
            "creator" => entry.creator.push(v),
            "rights" | "copyrightNotice" => entry.rights = Some(v),
            _ => {}
        }
    }
    Ok(out)
}

fn load_dk_positions(conn: &Connection) -> Result<BTreeMap<i64, GpsCoords>> {
    let mut out = BTreeMap::new();
    if !sqlite_table_exists(conn, "ImagePositions") {
        return Ok(out);
    }
    let cols = sqlite_table_columns(conn, "ImagePositions");
    let sel_alt = if cols.contains("altitude") {
        "altitude"
    } else {
        "NULL"
    };
    let sql =
        format!("SELECT imageid, latitudeNumber, longitudeNumber, {sel_alt} FROM ImagePositions");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ImagePositions: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<f64>>(1)?,
                row.get::<_, Option<f64>>(2)?,
                row.get::<_, Option<f64>>(3)?,
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, lat, lon, alt) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        if let (Some(la), Some(lo)) = (lat, lon)
            && la.is_finite()
            && lo.is_finite()
        {
            out.insert(
                id,
                GpsCoords {
                    latitude: la,
                    longitude: lo,
                    altitude_m: alt.filter(|a| a.is_finite()),
                },
            );
        }
    }
    Ok(out)
}

fn load_dk_tags(conn: &Connection) -> Result<BTreeMap<i64, DkTag>> {
    let mut out = BTreeMap::new();
    if !sqlite_table_exists(conn, "Tags") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT id, pid, name FROM Tags")
        .map_err(|e| CatalogError::Io(format!("query Tags: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                DkTag {
                    pid: row.get(1)?,
                    name: row.get(2)?,
                },
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, tag) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.insert(id, tag);
    }
    Ok(out)
}

fn resolve_dk_tag_path(id: i64, tags: &BTreeMap<i64, DkTag>) -> Option<String> {
    let mut segs = Vec::new();
    let mut cur = Some(id);
    let mut visited = BTreeSet::new();
    while let Some(tid) = cur {
        if tid <= 0 || !visited.insert(tid) {
            break;
        }
        let Some(t) = tags.get(&tid) else {
            break;
        };
        if !t.name.trim().is_empty() && t.name != "_Digikam_root_tag_" {
            segs.push(t.name.trim().to_owned());
        }
        cur = t.pid;
    }
    if segs.is_empty() {
        return None;
    }
    segs.reverse();
    Some(segs.join("|"))
}

fn load_dk_image_tags(conn: &Connection) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut out: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "ImageTags") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT imageid, tagid FROM ImageTags ORDER BY imageid, tagid")
        .map_err(|e| CatalogError::Io(format!("query ImageTags: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (imgid, tid) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.entry(imgid).or_default().push(tid);
    }
    Ok(out)
}

fn load_dk_image_history(conn: &Connection) -> Result<BTreeMap<i64, String>> {
    let mut out = BTreeMap::new();
    if !sqlite_table_exists(conn, "ImageHistory") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT imageid, history FROM ImageHistory")
        .map_err(|e| CatalogError::Io(format!("query ImageHistory: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, hist) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        if let Some(h) = hist.filter(|s| !s.trim().is_empty()) {
            out.insert(id, h);
        }
    }
    Ok(out)
}

fn decorate_digikam_sidecar(
    asset: &Asset,
    sidecar: &mut XmpSidecar,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    sidecar
        .namespaces
        .entry("digiKam".to_owned())
        .or_insert_with(|| NS_DIGIKAM.to_owned());

    let master = asset
        .variants
        .values()
        .find(|v| v.is_master)
        .or_else(|| asset.variants.values().next());

    // 1. digiKam:TagsList (`A/B/C`) — always clear stale element even if tags are empty
    remove_foreign_children(sidecar, NS_DIGIKAM, "TagsList");
    if !sidecar.metadata.tags.is_empty() {
        sidecar
            .foreign_children
            .push(render_digikam_tags_list_xml(&sidecar.metadata.tags));
        if opts.include_lossless_diagnostics {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Lossless,
                field: "digiKam:TagsList".to_owned(),
                asset_id: Some(asset.id),
                path: None,
                message: "exported slash-delimited digiKam:TagsList".to_owned(),
            });
        }
    }

    // 2. digiKam:ColorLabel (`0..=9`) — never resurrect cleared labels from passthrough
    remove_foreign_children(sidecar, NS_DIGIKAM, "ColorLabel");
    remove_foreign_attr(&mut sidecar.foreign_attrs, NS_DIGIKAM, "ColorLabel");
    if let Some(code) = sidecar
        .metadata
        .color_label
        .as_ref()
        .and_then(digikam_code_from_color)
    {
        upsert_foreign_attr(
            &mut sidecar.foreign_attrs,
            "digiKam",
            NS_DIGIKAM,
            "ColorLabel",
            code.to_string(),
        );
    }

    // 3. digiKam:PickLabel (`0..=3`) — clear stale attribute when flag is None (and not pending)
    let preserved_pick = master
        .and_then(|v| v.foreign_passthrough.get(PASSTHROUGH_DK_PICK_KEY))
        .map(String::as_str)
        .or_else(|| {
            sidecar
                .foreign_attribute(NS_DIGIKAM, "PickLabel")
                .filter(|v| *v == "2")
        });
    let pick_code = digikam_code_from_flag(asset.metadata.flag, preserved_pick);
    remove_foreign_children(sidecar, NS_DIGIKAM, "PickLabel");
    remove_foreign_attr(&mut sidecar.foreign_attrs, NS_DIGIKAM, "PickLabel");
    if pick_code > 0 {
        upsert_foreign_attr(
            &mut sidecar.foreign_attrs,
            "digiKam",
            NS_DIGIKAM,
            "PickLabel",
            pick_code.to_string(),
        );
        if pick_code == 2 {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Lossless,
                field: "digiKam:PickLabel".to_owned(),
                asset_id: Some(asset.id),
                path: None,
                message: "restored digiKam:PickLabel=2 (pending) losslessly".to_owned(),
            });
        }
    }

    // 4. Preserve digiKam:ImageHistory safely (validate XML subtree before raw insertion)
    if let Some(hist) = master.and_then(|v| v.foreign_passthrough.get(PASSTHROUGH_DK_HISTORY_KEY))
        && find_foreign_child_xml(sidecar, NS_DIGIKAM, "ImageHistory").is_none()
        && find_foreign_child_xml(sidecar, NS_DIGIKAM, "history").is_none()
        && sidecar
            .foreign_attribute(NS_DIGIKAM, "ImageHistory")
            .is_none()
    {
        if is_valid_digikam_history_element(hist, &sidecar.namespaces) {
            sidecar.foreign_children.push(hist.clone());
        } else {
            upsert_foreign_attr(
                &mut sidecar.foreign_attrs,
                "digiKam",
                NS_DIGIKAM,
                "ImageHistory",
                hist.clone(),
            );
        }
    }

    Ok(())
}

fn is_valid_digikam_history_element(xml: &str, namespaces: &BTreeMap<String, String>) -> bool {
    let trimmed = xml.trim();
    if !trimmed.starts_with('<') || trimmed.starts_with("<?") {
        return false;
    }
    let wrapped = wrap_foreign_child_xml(trimmed, namespaces);
    let Ok(doc) = Document::parse_with_options(
        &wrapped,
        ParsingOptions {
            allow_dtd: false,
            ..ParsingOptions::default()
        },
    ) else {
        return false;
    };
    let root = doc.root_element();
    if !root
        .children()
        .all(|n| n.is_element() || (n.is_text() && n.text().is_some_and(|t| t.trim().is_empty())))
    {
        return false;
    }
    let mut children = root.children().filter(|n| n.is_element());
    let Some(first) = children.next() else {
        return false;
    };
    if children.next().is_some() {
        return false;
    }
    first.tag_name().namespace() == Some(NS_DIGIKAM)
        && matches!(first.tag_name().name(), "ImageHistory" | "history")
}

fn export_digikam_dir(
    catalog: &CatalogState,
    dir: Option<&Path>,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let mut dk_opts = opts.clone();
    if dk_opts.sidecar_naming == SidecarNaming::Auto
        && dk_opts.policy.sidecar_naming == SidecarNaming::Auto
    {
        dk_opts.sidecar_naming = SidecarNaming::FileWithExt;
    }

    let _ = export_assets_to_xmp_dir(
        catalog,
        dir,
        &dk_opts,
        false,
        |asset, sidecar, rep| decorate_digikam_sidecar(asset, sidecar, &dk_opts, rep),
        report,
    )?;

    Ok(())
}

fn export_digikam_db_copy(
    catalog: &CatalogState,
    db_path: &Path,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let assets = catalog.active_assets();
    report.assets_processed = assets.len();

    let backup = write_sqlite_copy_verified(db_path, opts.dry_run, |conn| {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS AlbumRoots (
                 id INTEGER PRIMARY KEY, label TEXT, status INTEGER NOT NULL DEFAULT 0,
                 type INTEGER NOT NULL DEFAULT 1, identifier TEXT, specificPath TEXT
             );
             CREATE TABLE IF NOT EXISTS Albums (
                 id INTEGER PRIMARY KEY, albumRoot INTEGER NOT NULL, relativePath TEXT NOT NULL,
                 date TEXT, caption TEXT, collection TEXT
             );
             CREATE TABLE IF NOT EXISTS Images (
                 id INTEGER PRIMARY KEY, album INTEGER, name TEXT NOT NULL, status INTEGER NOT NULL DEFAULT 1,
                 category INTEGER NOT NULL DEFAULT 1, modificationDate TEXT, fileSize INTEGER, uniqueHash TEXT
             );
             CREATE TABLE IF NOT EXISTS ImageInformation (
                 imageid INTEGER PRIMARY KEY, rating INTEGER, creationDate TEXT, orientation INTEGER
             );
             CREATE TABLE IF NOT EXISTS ImageMetadata (
                 imageid INTEGER PRIMARY KEY, make TEXT, model TEXT, lens TEXT
             );
             CREATE TABLE IF NOT EXISTS ImageComments (
                 id INTEGER PRIMARY KEY, imageid INTEGER, type INTEGER, language TEXT, author TEXT, date TEXT, comment TEXT
             );
             CREATE TABLE IF NOT EXISTS ImageCopyright (
                 id INTEGER PRIMARY KEY, imageid INTEGER, property TEXT, value TEXT, extraValue TEXT
             );
             CREATE TABLE IF NOT EXISTS ImagePositions (
                 imageid INTEGER PRIMARY KEY, latitude TEXT, latitudeNumber REAL,
                 longitude TEXT, longitudeNumber REAL, altitude REAL
             );
             CREATE TABLE IF NOT EXISTS Tags (id INTEGER PRIMARY KEY, pid INTEGER, name TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS ImageTags (imageid INTEGER NOT NULL, tagid INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS ImageHistory (imageid INTEGER PRIMARY KEY, uuid TEXT, history TEXT);",
        )
        .map_err(|e| CatalogError::Io(format!("create digiKam schema: {e}")))?;

        let mut root_ids: BTreeMap<String, i64> = BTreeMap::new();
        let mut album_ids: BTreeMap<(i64, String), i64> = BTreeMap::new();
        let mut tag_ids: BTreeMap<(Option<i64>, String), i64> = BTreeMap::new();
        let mut next_tag_id = 1i64;
        let mut next_comment_id = 1i64;
        let mut next_copy_id = 1i64;

        for (idx, asset) in assets.iter().enumerate() {
            let img_id = (idx as i64) + 1;
            let rel = asset_export_rel_path(asset)?;
            let root_path = asset
                .locations
                .first()
                .map(|l| crate::common::file_uri_to_local_string(&l.endpoint_uri))
                .unwrap_or_else(|| ".".to_owned());
            let root_id = if let Some(&id) = root_ids.get(&root_path) {
                id
            } else {
                let id = (root_ids.len() as i64) + 1;
                conn.execute(
                    "INSERT INTO AlbumRoots (id, label, specificPath) VALUES (?1, ?2, ?3)",
                    params![id, "Mudroom Root", root_path],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
                root_ids.insert(root_path, id);
                id
            };

            let album_rel = if rel.parent_dir().is_empty() {
                "/".to_owned()
            } else {
                format!("/{}", rel.parent_dir())
            };
            let album_id = if let Some(&id) = album_ids.get(&(root_id, album_rel.clone())) {
                id
            } else {
                let id = (album_ids.len() as i64) + 1;
                conn.execute(
                    "INSERT INTO Albums (id, albumRoot, relativePath) VALUES (?1, ?2, ?3)",
                    params![id, root_id, album_rel],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
                album_ids.insert((root_id, album_rel), id);
                id
            };

            let byte_len = asset
                .locations
                .first()
                .and_then(|l| l.byte_len)
                .and_then(|b| i64::try_from(b).ok());
            conn.execute(
                "INSERT INTO Images (id, album, name, fileSize, uniqueHash) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![img_id, album_id, rel.file_name(), byte_len, asset.id.to_hex()],
            )
            .map_err(|e| CatalogError::Io(e.to_string()))?;

            let db_rating = if asset.metadata.rating == Rating::UNRATED
                || asset.metadata.rating == Rating::REJECTED
            {
                -1i64
            } else {
                i64::from(asset.metadata.rating.as_i8())
            };
            conn.execute(
                "INSERT INTO ImageInformation (imageid, rating, creationDate, orientation) VALUES (?1, ?2, ?3, ?4)",
                params![
                    img_id,
                    db_rating,
                    asset.metadata.capture_time,
                    asset.metadata.orientation.map(|o| i64::from(o.as_u8())),
                ],
            )
            .map_err(|e| CatalogError::Io(e.to_string()))?;

            conn.execute(
                "INSERT INTO ImageMetadata (imageid, make, model, lens) VALUES (?1, ?2, ?3, ?4)",
                params![
                    img_id,
                    asset.metadata.camera_make,
                    asset.metadata.camera_model,
                    asset.metadata.lens,
                ],
            )
            .map_err(|e| CatalogError::Io(e.to_string()))?;

            if let Some(ref title) = asset.metadata.title {
                conn.execute(
                    "INSERT INTO ImageComments (id, imageid, type, comment) VALUES (?1, ?2, 3, ?3)",
                    params![next_comment_id, img_id, title],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
                next_comment_id += 1;
            }
            if let Some(ref desc) = asset.metadata.description {
                conn.execute(
                    "INSERT INTO ImageComments (id, imageid, type, comment) VALUES (?1, ?2, 1, ?3)",
                    params![next_comment_id, img_id, desc],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
                next_comment_id += 1;
            }
            for c in &asset.metadata.creator {
                conn.execute(
                    "INSERT INTO ImageCopyright (id, imageid, property, value) VALUES (?1, ?2, 'creator', ?3)",
                    params![next_copy_id, img_id, c],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
                next_copy_id += 1;
            }
            if let Some(ref rights) = asset.metadata.rights {
                conn.execute(
                    "INSERT INTO ImageCopyright (id, imageid, property, value) VALUES (?1, ?2, 'rights', ?3)",
                    params![next_copy_id, img_id, rights],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
                next_copy_id += 1;
            }
            if let Some(gps) = asset.metadata.gps {
                conn.execute(
                    "INSERT INTO ImagePositions (imageid, latitudeNumber, longitudeNumber, altitude) VALUES (?1, ?2, ?3, ?4)",
                    params![img_id, gps.latitude, gps.longitude, gps.altitude_m],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
            }

            let master = asset
                .variants
                .values()
                .find(|v| v.is_master)
                .or_else(|| asset.variants.values().next());
            let mut db_tag_paths: Vec<Vec<String>> = asset
                .metadata
                .tags
                .iter()
                .map(|t| t.segments().map(ToOwned::to_owned).collect())
                .collect();

            if let Some(ref lbl) = asset.metadata.color_label {
                db_tag_paths.push(vec![
                    "_Digikam_Internal_Tags_".to_owned(),
                    format!("Color Label {}", lbl.as_str()),
                ]);
            }
            let preserved_pick = master
                .and_then(|v| v.foreign_passthrough.get(PASSTHROUGH_DK_PICK_KEY))
                .map(String::as_str);
            let pick_code = digikam_code_from_flag(asset.metadata.flag, preserved_pick);
            let pick_tag_name = match pick_code {
                1 => Some("Pick Label Rejected"),
                2 => Some("Pick Label Pending"),
                3 => Some("Pick Label Accepted"),
                _ => None,
            };
            if let Some(pt) = pick_tag_name {
                db_tag_paths.push(vec!["_Digikam_Internal_Tags_".to_owned(), pt.to_owned()]);
            }

            for segs in db_tag_paths {
                let mut parent_id = None;
                for seg in segs {
                    let key = (parent_id, seg.clone());
                    let tid = if let Some(&id) = tag_ids.get(&key) {
                        id
                    } else {
                        let id = next_tag_id;
                        next_tag_id += 1;
                        conn.execute(
                            "INSERT INTO Tags (id, pid, name) VALUES (?1, ?2, ?3)",
                            params![id, parent_id.unwrap_or(0), seg],
                        )
                        .map_err(|e| CatalogError::Io(e.to_string()))?;
                        tag_ids.insert(key, id);
                        id
                    };
                    parent_id = Some(tid);
                }
                if let Some(leaf_tid) = parent_id {
                    conn.execute(
                        "INSERT INTO ImageTags (imageid, tagid) VALUES (?1, ?2)",
                        params![img_id, leaf_tid],
                    )
                    .map_err(|e| CatalogError::Io(e.to_string()))?;
                }
            }

            if let Some(hist) =
                master.and_then(|v| v.foreign_passthrough.get(PASSTHROUGH_DK_HISTORY_KEY))
            {
                conn.execute(
                    "INSERT INTO ImageHistory (imageid, history) VALUES (?1, ?2)",
                    params![img_id, hist],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
            }

            report.assets_updated += 1;
        }
        Ok(())
    })?;

    if let Some(bak) = backup {
        report.warnings.push(format!(
            "backed up existing digiKam database to '{}'",
            bak.display()
        ));
    }
    Ok(())
}
