use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::{
    adapter::{
        CatalogExporter, CatalogImporter, ConversionDirection, ConversionReport, ExportOptions,
        ExportTarget, FidelityTier, FieldDiagnostic, FolderCollectionPolicy, ImportOptions,
        ImportOutput, ImportSource, VirtualCopyPolicy,
    },
    common::{
        ImportedAssetInfo, PASSTHROUGH_XMP_FOREIGN_KEY, XmpForeignEnvelope, apply_iptc_to_sidecar,
        apply_sidecar_to_state, asset_export_rel_path, collect_xmp_files_in_dir, dir_endpoint_uri,
        export_assets_to_xmp_dir, extract_foreign_child_rdf_list, extract_iptc_from_sidecar,
        find_foreign_child_xml, hash_file_blake3, make_event, mark_asset_surrogate,
        non_empty_parent, normalize_color_label_for_policy, now_unix_ms, offline_surrogate_id,
        open_sqlite_readonly, probe_xmp_paired_media, remove_foreign_children, sanitize_rel_path,
        sqlite_table_columns, sqlite_table_exists, unix_secs_to_iso8601, upsert_foreign_attr,
        write_sqlite_copy_verified,
    },
    crdt::{CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        Asset, AssetKey, CollectionId, CollectionRole, ColorLabel, Flag, GpsCoords,
        LocationBinding, Orientation, Rating, TagPath, Variant, VariantId, VariantRef,
    },
    xmp::{DEFAULT_MAX_XMP_BYTES, SidecarNaming, XmpSidecar, sidecar_rel_path},
};

/// darktable XMP namespace (`darktable:`).
pub const NS_DARKTABLE: &str = "http://darktable.sf.net/";

const PASSTHROUGH_DARKTABLE_KEY: &str = "darktable";
const PASSTHROUGH_DT_COLORLABELS_KEY: &str = "darktable_colorlabels";
const PASSTHROUGH_DT_INTERNAL_TAGS_KEY: &str = "darktable_internal_tags";
const PASSTHROUGH_DT_DB_HISTORY_KEY: &str = "darktable_db_history";

/// Bidirectional adapter for **darktable** (`library.db` + `data.db` SQLite + `<file>.<ext>.xmp` & `_NN` duplicates).
#[derive(Debug, Default, Clone, Copy)]
pub struct DarktableAdapter;

/// Maps a darktable color-label index (`0..=4`) to its canonical [`ColorLabel`].
pub fn darktable_color_from_code(code: i64) -> Option<ColorLabel> {
    let name = match code {
        0 => "Red",
        1 => "Yellow",
        2 => "Green",
        3 => "Blue",
        4 => "Purple",
        _ => return None,
    };
    ColorLabel::parse(name).ok()
}

/// Maps a [`ColorLabel`] to darktable's numeric color-label code (`0..=4`).
pub fn darktable_code_from_color(label: &ColorLabel) -> Option<u8> {
    match label.canonical_key().as_str() {
        "red" => Some(0),
        "yellow" | "orange" => Some(1),
        "green" => Some(2),
        "blue" => Some(3),
        "purple" | "pink" | "magenta" => Some(4),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DarktableHistorySnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    xmp_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_presets_applied: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_end: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    iop_order_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    iop_order_list: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_params: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_xml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    masks_history_xml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    iop_order_list_xml: Option<String>,
}

impl DarktableHistorySnapshot {
    fn from_sidecar(sidecar: &XmpSidecar) -> Option<Self> {
        let snap = Self {
            xmp_version: sidecar
                .foreign_attribute(NS_DARKTABLE, "xmp_version")
                .map(ToOwned::to_owned),
            auto_presets_applied: sidecar
                .foreign_attribute(NS_DARKTABLE, "auto_presets_applied")
                .map(ToOwned::to_owned),
            history_end: sidecar
                .foreign_attribute(NS_DARKTABLE, "history_end")
                .map(ToOwned::to_owned),
            iop_order_version: sidecar
                .foreign_attribute(NS_DARKTABLE, "iop_order_version")
                .map(ToOwned::to_owned),
            iop_order_list: sidecar
                .foreign_attribute(NS_DARKTABLE, "iop_order_list")
                .map(ToOwned::to_owned),
            raw_params: sidecar
                .foreign_attribute(NS_DARKTABLE, "raw_params")
                .map(ToOwned::to_owned),
            history_xml: find_foreign_child_xml(sidecar, NS_DARKTABLE, "history")
                .map(ToOwned::to_owned),
            masks_history_xml: find_foreign_child_xml(sidecar, NS_DARKTABLE, "masks_history")
                .map(ToOwned::to_owned),
            iop_order_list_xml: find_foreign_child_xml(sidecar, NS_DARKTABLE, "iop_order_list")
                .map(ToOwned::to_owned),
        };
        if snap.xmp_version.is_none()
            && snap.auto_presets_applied.is_none()
            && snap.history_end.is_none()
            && snap.iop_order_version.is_none()
            && snap.iop_order_list.is_none()
            && snap.raw_params.is_none()
            && snap.history_xml.is_none()
            && snap.masks_history_xml.is_none()
            && snap.iop_order_list_xml.is_none()
        {
            None
        } else {
            Some(snap)
        }
    }

    fn apply_to_sidecar(&self, sidecar: &mut XmpSidecar) {
        sidecar
            .namespaces
            .entry("darktable".to_owned())
            .or_insert_with(|| NS_DARKTABLE.to_owned());
        let mut set_attr = |k: &str, v: Option<&str>| {
            if let Some(val) = v
                && sidecar.foreign_attribute(NS_DARKTABLE, k).is_none()
            {
                upsert_foreign_attr(
                    &mut sidecar.foreign_attrs,
                    "darktable",
                    NS_DARKTABLE,
                    k,
                    val,
                );
            }
        };
        set_attr("xmp_version", self.xmp_version.as_deref());
        set_attr("auto_presets_applied", self.auto_presets_applied.as_deref());
        set_attr("history_end", self.history_end.as_deref());
        set_attr("iop_order_version", self.iop_order_version.as_deref());
        set_attr("iop_order_list", self.iop_order_list.as_deref());
        set_attr("raw_params", self.raw_params.as_deref());

        for (local, xml_opt) in [
            ("history", self.history_xml.as_deref()),
            ("masks_history", self.masks_history_xml.as_deref()),
            ("iop_order_list", self.iop_order_list_xml.as_deref()),
        ] {
            if let Some(xml) = xml_opt
                && find_foreign_child_xml(sidecar, NS_DARKTABLE, local).is_none()
            {
                sidecar.foreign_children.push(xml.to_owned());
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DtDbHistoryRow {
    num: i64,
    module: i64,
    operation: String,
    enabled: i64,
    op_params_hex: String,
    multi_priority: i64,
    multi_name: String,
}

#[derive(Debug, Clone)]
struct DtImageRow {
    id: i64,
    film_id: i64,
    filename: String,
    version: i64,
    flags: i64,
    rating: Option<i64>,
    datetime_taken: Option<String>,
    maker: Option<String>,
    model: Option<String>,
    lens: Option<String>,
    orientation: Option<i64>,
    longitude: Option<f64>,
    latitude: Option<f64>,
    version_name: Option<String>,
}

impl CatalogImporter for DarktableAdapter {
    fn format_id(&self) -> &'static str {
        "darktable"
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
                import_darktable_sidecars(items, opts, &mut report)
            }
            ImportSource::Bytes { name, data } => {
                let xml = std::str::from_utf8(data).map_err(|e| {
                    CatalogError::InvalidXmp(format!("darktable XMP must be UTF-8: {e}"))
                })?;
                let rel = sanitize_rel_path(name)?;
                import_darktable_sidecars(
                    vec![(rel, xml.to_owned(), None, None)],
                    opts,
                    &mut report,
                )
            }
            ImportSource::Path(path) => {
                if !path.exists() {
                    return Err(CatalogError::NotFound(format!(
                        "darktable source '{}' does not exist",
                        path.display()
                    )));
                }
                if path.is_file() {
                    if is_sqlite_db_path(path) {
                        import_darktable_db(path, opts, &mut report)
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
                        import_darktable_sidecars(
                            vec![(rel, xml, Some(path.clone()), Some(ep))],
                            opts,
                            &mut report,
                        )
                    } else {
                        Err(CatalogError::invalid_field(
                            "source",
                            format!(
                                "unsupported darktable file '{}'; expected library.db or .xmp",
                                path.display()
                            ),
                        ))
                    }
                } else {
                    let lib_db = path.join("library.db");
                    if lib_db.is_file() {
                        import_darktable_db(&lib_db, opts, &mut report)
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
                        import_darktable_sidecars(items, opts, &mut report)
                    }
                }
            }
            ImportSource::Uri(_) => Err(CatalogError::invalid_field(
                "source",
                "darktable adapter expects a local Path, Sidecars, or Bytes source",
            )),
        }
    }
}

impl CatalogExporter for DarktableAdapter {
    fn format_id(&self) -> &'static str {
        "darktable"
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
                export_darktable_dir(catalog, None, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(path) if is_sqlite_db_path(path) => {
                if !opts.allow_db_copy_write && !dry_run {
                    return Err(CatalogError::Conflict(
                        "direct darktable SQLite export requires ExportOptions::allow_db_copy_write = true (preview with --dry-run first)".to_owned(),
                    ));
                }
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_darktable_db_copy(catalog, path, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(dir) => {
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_darktable_dir(catalog, Some(dir), &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Uri(_) => Err(CatalogError::invalid_field(
                "target",
                "darktable adapter expects a local Path or DryRun target",
            )),
        }
    }
}

fn is_sqlite_db_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "db" | "sqlite" | "sqlite3"))
}

fn strip_xmp_suffix_ignore_ascii_case(s: &str) -> Option<&str> {
    let (inner, ext) = s.rsplit_once('.')?;
    (!inner.is_empty() && ext.eq_ignore_ascii_case("xmp")).then_some(inner)
}

fn split_darktable_duplicate_xmp(xmp_rel: &RelPath) -> Option<(RelPath, String)> {
    let inner = strip_xmp_suffix_ignore_ascii_case(xmp_rel.file_name())?;
    let (stem, ext) = inner.rsplit_once('.')?;
    let (base_stem, dup_suffix) = stem.rsplit_once('_')?;
    if base_stem.is_empty()
        || dup_suffix.len() < 2
        || !dup_suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let parent = xmp_rel.parent_dir();
    let master_file = if parent.is_empty() {
        format!("{base_stem}.{ext}")
    } else {
        format!("{parent}/{base_stem}.{ext}")
    };
    RelPath::parse(&master_file)
        .ok()
        .map(|rel| (rel, dup_suffix.to_owned()))
}

fn is_darktable_internal_tag(tag: &TagPath) -> bool {
    let s = tag.as_str();
    s.eq_ignore_ascii_case("darktable")
        || s.get(..10)
            .is_some_and(|pfx| pfx.eq_ignore_ascii_case("darktable|"))
}

fn extract_darktable_color_codes(sidecar: &XmpSidecar) -> Vec<u8> {
    let mut codes = Vec::new();
    for raw in extract_foreign_child_rdf_list(sidecar, NS_DARKTABLE, "colorlabels") {
        if let Ok(code) = raw.trim().parse::<u8>()
            && code <= 4
            && !codes.contains(&code)
        {
            codes.push(code);
        }
    }
    codes
}

fn render_darktable_colorlabels_xml(codes: &[u8]) -> String {
    let mut out = String::from("<darktable:colorlabels><rdf:Seq>");
    for &c in codes {
        out.push_str("<rdf:li>");
        out.push_str(&c.to_string());
        out.push_str("</rdf:li>");
    }
    out.push_str("</rdf:Seq></darktable:colorlabels>");
    out
}

fn sanitize_and_preserve_dt_sidecar(
    sidecar: &XmpSidecar,
    variant: &mut Variant,
    asset_id: AssetId,
    path_ctx: &str,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<(Vec<TagPath>, Option<ColorLabel>, Flag, Rating)> {
    // 1. Rating = -1 -> Reject
    let mut flag = sidecar.metadata.flag;
    let rating = sidecar.metadata.rating;
    if rating == Rating::REJECTED && flag == Flag::None {
        flag = Flag::Reject;
    }

    // 2. Multi-color darktable:colorlabels
    let codes = extract_darktable_color_codes(sidecar);
    let mut primary_color = sidecar.metadata.color_label.clone();
    if !codes.is_empty() {
        variant.foreign_passthrough.insert(
            PASSTHROUGH_DT_COLORLABELS_KEY.to_owned(),
            serde_json::to_string(&codes)?,
        );
        if primary_color.is_none()
            && let Some(first_lbl) = darktable_color_from_code(i64::from(codes[0]))
        {
            primary_color = normalize_color_label_for_policy(
                first_lbl.as_str(),
                opts.policy.color_labels,
                false,
                report,
                Some(asset_id),
                "darktable:colorlabels",
            )?;
        }
        if codes.len() > 1 {
            let names: Vec<String> = codes
                .iter()
                .filter_map(|&c| darktable_color_from_code(i64::from(c)).map(|l| l.to_string()))
                .collect();
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "darktable:colorlabels".to_owned(),
                asset_id: Some(asset_id),
                path: Some(path_ctx.to_owned()),
                message: format!(
                    "collapsed multi-color darktable:colorlabels [{}] to primary xmp:Label '{}'; full sequence preserved verbatim in passthrough",
                    names.join(", "),
                    primary_color.as_ref().map_or("None", ColorLabel::as_str)
                ),
            });
        }
    }

    // 3. Strip internal `darktable|*` tags from user tags while preserving them in passthrough
    let mut user_tags = Vec::new();
    let mut internal_tags = Vec::new();
    for tag in &sidecar.metadata.tags {
        if is_darktable_internal_tag(tag) {
            internal_tags.push(tag.to_string());
        } else {
            user_tags.push(tag.clone());
        }
    }
    if !internal_tags.is_empty() {
        variant.foreign_passthrough.insert(
            PASSTHROUGH_DT_INTERNAL_TAGS_KEY.to_owned(),
            serde_json::to_string(&internal_tags)?,
        );
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "darktable|*".to_owned(),
            asset_id: Some(asset_id),
            path: Some(path_ctx.to_owned()),
            message: format!(
                "stripped {} internal darktable|* tag(s) from canonical keywords and preserved in passthrough",
                internal_tags.len()
            ),
        });
    }

    // 4. Verbatim darktable:history / iop_order* / masks_history passthrough
    if let Some(snap) = DarktableHistorySnapshot::from_sidecar(sidecar) {
        variant.foreign_passthrough.insert(
            PASSTHROUGH_DARKTABLE_KEY.to_owned(),
            serde_json::to_string(&snap)?,
        );
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "darktable:history".to_owned(),
            asset_id: Some(asset_id),
            path: Some(path_ctx.to_owned()),
            message: "preserved darktable:history, masks_history, and iop_order* verbatim"
                .to_owned(),
        });
    }

    if let Some(env) = XmpForeignEnvelope::from_sidecar(sidecar)
        && !env.is_empty()
    {
        variant.foreign_passthrough.insert(
            PASSTHROUGH_XMP_FOREIGN_KEY.to_owned(),
            serde_json::to_string(&env)?,
        );
    }

    Ok((user_tags, primary_color, flag, rating))
}

fn import_darktable_sidecars(
    items: Vec<(RelPath, String, Option<PathBuf>, Option<EndpointUri>)>,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    let all_rels_lower: BTreeSet<String> = items
        .iter()
        .map(|(r, _, _, _)| r.as_str().to_ascii_lowercase())
        .collect();
    let mut masters = Vec::new();
    let mut duplicates = Vec::new();

    for item in items {
        let (ref rel, _, ref disk_path, _) = item;
        if let Some((master_media_rel, dup_num)) = split_darktable_duplicate_xmp(rel) {
            let own_media_exists = disk_path.as_ref().is_some_and(|p| {
                p.parent()
                    .and_then(|d| {
                        strip_xmp_suffix_ignore_ascii_case(rel.file_name())
                            .map(|inner| d.join(inner).is_file())
                    })
                    .unwrap_or(false)
            });
            let master_sidecar_rel =
                sidecar_rel_path(&master_media_rel, SidecarNaming::FileWithExt)?;
            let master_media_exists = disk_path.as_ref().is_some_and(|p| {
                p.parent()
                    .map(|d| d.join(master_media_rel.file_name()).is_file())
                    .unwrap_or(false)
            });
            if !own_media_exists
                && (master_media_exists
                    || all_rels_lower.contains(&master_sidecar_rel.as_str().to_ascii_lowercase()))
            {
                duplicates.push((item, master_media_rel, dup_num));
                continue;
            }
        }
        masters.push(item);
    }

    let mut media_rel_to_asset: BTreeMap<RelPath, AssetId> = BTreeMap::new();

    for (rel, xml, disk_path, endpoint_uri) in masters {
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
        } else if let Some(stripped) = strip_xmp_suffix_ignore_ascii_case(rel.as_str())
            && let Ok(r) = RelPath::parse(stripped)
        {
            media_rel = r;
        }

        let (asset_id, is_surrogate) = match (hashed_id, sidecar.asset_id) {
            (Some(h), _) => (h, false),
            (None, Some(id)) => (id, false),
            (None, None) => {
                let id = offline_surrogate_id("darktable", media_rel.as_str());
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
        media_rel_to_asset.insert(media_rel.clone(), asset_id);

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

        let mut clean_sidecar = sidecar.clone();
        let mut master_variant = Variant {
            id: VariantId::master(),
            name: None,
            is_master: true,
            look_profile_id: sidecar.look_profile_id.clone(),
            edit_delta: sidecar.edit_delta.clone().unwrap_or_default(),
            foreign_passthrough: BTreeMap::new(),
        };
        let (user_tags, primary_color, flag, rating) = sanitize_and_preserve_dt_sidecar(
            &sidecar,
            &mut master_variant,
            asset_id,
            rel.as_str(),
            opts,
            report,
        )?;
        clean_sidecar.metadata.tags = user_tags.into_iter().collect();
        clean_sidecar.metadata.color_label = primary_color;
        clean_sidecar.metadata.flag = flag;
        clean_sidecar.metadata.rating = rating;
        if clean_sidecar.variants.is_empty() {
            clean_sidecar.variants = vec![master_variant];
        } else if let Some(m) = clean_sidecar.variants.iter_mut().find(|v| v.is_master) {
            for (k, v) in master_variant.foreign_passthrough {
                m.foreign_passthrough.insert(k, v);
            }
        }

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
            &clean_sidecar,
        )?;
        if is_surrogate {
            mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
        }
        report.assets_processed += 1;
        if is_new {
            report.assets_created += 1;
        } else {
            report.assets_updated += 1;
        }
    }

    // Attach `_NN` duplicate virtual copy sidecars to their master asset.
    for ((rel, xml, _disk_path, _ep), master_media_rel, dup_num) in duplicates {
        let sidecar = XmpSidecar::parse(&xml)?;
        let mut used_surrogate = false;
        let asset_id = if let Some(id) = media_rel_to_asset.get(&master_media_rel).copied() {
            id
        } else if let Some(id) = sidecar.asset_id {
            id
        } else {
            used_surrogate = true;
            offline_surrogate_id("darktable", master_media_rel.as_str())
        };
        if !state.assets.contains_key(&AssetKey(asset_id)) {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertAsset {
                    asset_id,
                    byte_len: None,
                    format: None,
                    pair_key: None,
                },
            )?;
            state.apply_event(&ev)?;
            if used_surrogate {
                crate::common::mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
            }
            report.assets_processed += 1;
            report.assets_created += 1;
        }

        let existing_dup = sidecar
            .variants
            .iter()
            .find(|v| !v.is_master && v.id != VariantId::master());
        let vid = existing_dup
            .map(|v| v.id.clone())
            .unwrap_or(VariantId::parse(&format!("dt-v{dup_num}"))?);
        let mut variant = Variant {
            id: vid,
            name: existing_dup
                .and_then(|v| v.name.clone())
                .or_else(|| Some(format!("version {dup_num}"))),
            is_master: false,
            look_profile_id: sidecar.look_profile_id.clone(),
            edit_delta: sidecar.edit_delta.clone().unwrap_or_default(),
            foreign_passthrough: existing_dup
                .map(|v| v.foreign_passthrough.clone())
                .unwrap_or_default(),
        };
        let _ = sanitize_and_preserve_dt_sidecar(
            &sidecar,
            &mut variant,
            asset_id,
            rel.as_str(),
            opts,
            report,
        )?;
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

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn import_darktable_db(
    db_path: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let (lib_conn, _lib_guard) = open_sqlite_readonly(db_path, opts.ignore_locks, report)?;
    if !sqlite_table_exists(&lib_conn, "images") || !sqlite_table_exists(&lib_conn, "film_rolls") {
        return Err(CatalogError::invalid_field(
            "darktable",
            format!(
                "'{}' is missing required darktable tables (images / film_rolls)",
                db_path.display()
            ),
        ));
    }

    let db_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let data_db_path = db_dir.join("data.db");
    let data_conn_pair = if data_db_path.is_file() {
        Some(open_sqlite_readonly(
            &data_db_path,
            opts.ignore_locks,
            report,
        )?)
    } else {
        None
    };
    let data_conn = data_conn_pair.as_ref().map(|(c, _)| c);

    let film_rolls = load_dt_film_rolls(&lib_conn)?;
    let images = load_dt_images(&lib_conn)?;
    let color_labels = load_dt_color_labels(&lib_conn)?;
    let tags_map = load_dt_tags(data_conn, &lib_conn)?;
    let tagged_images = load_dt_tagged_images(&lib_conn)?;
    let db_history = load_dt_history(&lib_conn)?;
    let db_meta = load_dt_metadata(&lib_conn)?;

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    // Group image rows by `(film_id, filename)` so version 0 (master) + version N (duplicates) share one AssetId.
    let mut groups: BTreeMap<(i64, String), Vec<&DtImageRow>> = BTreeMap::new();
    for img in &images {
        groups
            .entry((img.film_id, img.filename.clone()))
            .or_default()
            .push(img);
    }

    let mut film_roll_items: BTreeMap<i64, Vec<VariantRef>> = BTreeMap::new();

    for ((film_id, filename), mut rows) in groups {
        rows.sort_by_key(|r| r.version);
        let folder_str = film_rolls.get(&film_id).map_or("", String::as_str);
        let folder_path = if folder_str.is_empty() {
            db_dir.to_path_buf()
        } else {
            PathBuf::from(folder_str)
        };
        let ep_dir = if folder_path.is_absolute() {
            folder_path.clone()
        } else {
            db_dir.join(&folder_path)
        };
        let endpoint_uri = dir_endpoint_uri(&ep_dir)?;
        let rel_path = sanitize_rel_path(filename.as_str())?;
        let media_disk = ep_dir.join(rel_path.as_str());

        let (present, byte_len, physical_id) = if media_disk.is_file() {
            let (id, len) = hash_file_blake3(&media_disk)?;
            (true, Some(len), Some(id))
        } else {
            (false, None, None)
        };

        let master_xmp_rel = sidecar_rel_path(&rel_path, SidecarNaming::FileWithExt)?;
        let master_xmp_disk = ep_dir.join(master_xmp_rel.as_str());
        let master_sidecar = if master_xmp_disk.is_file() {
            let xml = read_limited_string(&master_xmp_disk, "XMP", DEFAULT_MAX_XMP_BYTES)?;
            let parsed = XmpSidecar::parse(&xml)?;
            Some((master_xmp_rel.clone(), xml, parsed))
        } else {
            None
        };

        let (asset_id, is_surrogate) = match (
            physical_id,
            master_sidecar.as_ref().and_then(|(_, _, s)| s.asset_id),
        ) {
            (Some(id), _) => (id, false),
            (None, Some(id)) => (id, false),
            (None, None) => {
                let id = offline_surrogate_id("darktable", &format!("{folder_str}/{filename}"));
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
            sidecar_path: master_sidecar.as_ref().map(|(r, _, _)| r.clone()),
            sidecar_blake3: master_sidecar
                .as_ref()
                .map(|(_, xml, _)| AssetId(blake3::hash(xml.as_bytes()))),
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
                binding: location,
            },
        )?;
        state.apply_event(&ev)?;

        let primary_row = rows[0];
        // Capture info from DB + master XMP
        let mut capture_time = primary_row.datetime_taken.clone();
        let mut camera_make = primary_row.maker.clone();
        let mut camera_model = primary_row.model.clone();
        let mut lens = primary_row.lens.clone();
        let mut orientation = primary_row
            .orientation
            .and_then(|o| u8::try_from(o).ok())
            .and_then(|o| Orientation::new(o).ok());
        let mut gps = match (primary_row.latitude, primary_row.longitude) {
            (Some(lat), Some(lon))
                if lat.is_finite()
                    && lon.is_finite()
                    && (-90.0..=90.0).contains(&lat)
                    && (-180.0..=180.0).contains(&lon) =>
            {
                Some(GpsCoords {
                    latitude: lat,
                    longitude: lon,
                    altitude_m: None,
                })
            }
            _ => None,
        };
        if let Some((_, _, ref sc)) = master_sidecar {
            if capture_time.is_none() {
                capture_time = sc.metadata.capture_time.clone();
            }
            if camera_make.is_none() {
                camera_make = sc.metadata.camera_make.clone();
            }
            if camera_model.is_none() {
                camera_model = sc.metadata.camera_model.clone();
            }
            if lens.is_none() {
                lens = sc.metadata.lens.clone();
            }
            if orientation.is_none() {
                orientation = sc.metadata.orientation;
            }
            if gps.is_none() {
                gps = sc.metadata.gps;
            }
            if let Some(iptc) = extract_iptc_from_sidecar(sc) {
                let ev = make_event(&mut clock, now_ms, CatalogOp::SetIptc { asset_id, iptc })?;
                state.apply_event(&ev)?;
            }
        }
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

        // Metadata (title, description, creator, rights) from DB meta_data or XMP
        let meta_entry = db_meta.get(&primary_row.id);
        if let Some(title) = meta_entry.and_then(|m| m.title.clone()).or_else(|| {
            master_sidecar
                .as_ref()
                .and_then(|(_, _, s)| s.metadata.title.clone())
        }) {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetTitle {
                    asset_id,
                    title: Some(title),
                },
            )?;
            state.apply_event(&ev)?;
        }
        if let Some(desc) = meta_entry.and_then(|m| m.description.clone()).or_else(|| {
            master_sidecar
                .as_ref()
                .and_then(|(_, _, s)| s.metadata.description.clone())
        }) {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetDescription {
                    asset_id,
                    description: Some(desc),
                },
            )?;
            state.apply_event(&ev)?;
        }
        let creators = meta_entry
            .map(|m| m.creator.clone())
            .filter(|c| !c.is_empty())
            .or_else(|| {
                master_sidecar
                    .as_ref()
                    .map(|(_, _, s)| s.metadata.creator.clone())
                    .filter(|c| !c.is_empty())
            })
            .unwrap_or_default();
        if !creators.is_empty() {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetCreator {
                    asset_id,
                    creator: creators,
                },
            )?;
            state.apply_event(&ev)?;
        }
        if let Some(rights) = meta_entry.and_then(|m| m.rights.clone()).or_else(|| {
            master_sidecar
                .as_ref()
                .and_then(|(_, _, s)| s.metadata.rights.clone())
        }) {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetRights {
                    asset_id,
                    rights: Some(rights),
                },
            )?;
            state.apply_event(&ev)?;
        }

        // Rating & reject flag from DB (`flags & 8` or `rating == -1`) or master XMP
        let db_rejected = (primary_row.flags & 8) != 0 || primary_row.rating == Some(-1);
        let db_stars = primary_row
            .rating
            .filter(|&r| (0..=5).contains(&r))
            .unwrap_or(primary_row.flags & 7);
        let (rating, flag) = if db_rejected
            || master_sidecar
                .as_ref()
                .is_some_and(|(_, _, s)| s.metadata.rating == Rating::REJECTED)
        {
            (Rating::REJECTED, Flag::Reject)
        } else if let Some((_, _, ref sc)) = master_sidecar
            && sc.metadata.rating != Rating::UNRATED
        {
            (sc.metadata.rating, sc.metadata.flag)
        } else {
            let r = i8::try_from(db_stars)
                .ok()
                .and_then(|v| Rating::new(v).ok())
                .unwrap_or(Rating::UNRATED);
            let f = master_sidecar
                .as_ref()
                .map_or(Flag::None, |(_, _, s)| s.metadata.flag);
            (r, f)
        };
        if rating != Rating::UNRATED {
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::SetRating { asset_id, rating },
            )?;
            state.apply_event(&ev)?;
        }
        if flag != Flag::None {
            let ev = make_event(&mut clock, now_ms, CatalogOp::SetFlag { asset_id, flag })?;
            state.apply_event(&ev)?;
        }

        // Multi-color labels from DB `color_labels` + XMP `darktable:colorlabels`
        let mut dt_codes: Vec<u8> = color_labels
            .get(&primary_row.id)
            .map(|cs| {
                cs.iter()
                    .filter_map(|&c| u8::try_from(c).ok())
                    .filter(|&c| c <= 4)
                    .collect()
            })
            .unwrap_or_default();
        if dt_codes.is_empty()
            && let Some((_, _, ref sc)) = master_sidecar
        {
            dt_codes = extract_darktable_color_codes(sc);
        }
        let primary_color = dt_codes
            .first()
            .and_then(|&c| darktable_color_from_code(i64::from(c)))
            .or_else(|| {
                master_sidecar
                    .as_ref()
                    .and_then(|(_, _, s)| s.metadata.color_label.clone())
            });
        if let Some(ref lbl) = primary_color {
            let norm = normalize_color_label_for_policy(
                lbl.as_str(),
                opts.policy.color_labels,
                false,
                report,
                Some(asset_id),
                "darktable:colorlabels",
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
        if dt_codes.len() > 1 {
            let names: Vec<String> = dt_codes
                .iter()
                .filter_map(|&c| darktable_color_from_code(i64::from(c)).map(|l| l.to_string()))
                .collect();
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "darktable:colorlabels".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: format!(
                    "collapsed multi-color darktable:colorlabels [{}] to primary xmp:Label '{}'; full sequence preserved verbatim",
                    names.join(", "),
                    primary_color.as_ref().map_or("None", ColorLabel::as_str)
                ),
            });
        }

        // Tags from DB (`tags` + `tagged_images`) + master XMP, stripping `darktable|*`
        let mut internal_tags = Vec::new();
        let mut raw_tag_names = BTreeSet::new();
        if let Some(tag_ids) = tagged_images.get(&primary_row.id) {
            for tid in tag_ids {
                if let Some(name) = tags_map.get(tid) {
                    raw_tag_names.insert(name.clone());
                }
            }
        }
        for raw_name in raw_tag_names {
            if let Ok(tp) = TagPath::parse(&raw_name) {
                if is_darktable_internal_tag(&tp) {
                    internal_tags.push(tp.to_string());
                } else {
                    let ev =
                        make_event(&mut clock, now_ms, CatalogOp::AddTag { asset_id, tag: tp })?;
                    state.apply_event(&ev)?;
                }
            }
        }
        if let Some((_, _, ref sc)) = master_sidecar {
            for tp in &sc.metadata.tags {
                if is_darktable_internal_tag(tp) {
                    if !internal_tags.contains(&tp.to_string()) {
                        internal_tags.push(tp.to_string());
                    }
                } else {
                    let ev = make_event(
                        &mut clock,
                        now_ms,
                        CatalogOp::AddTag {
                            asset_id,
                            tag: tp.clone(),
                        },
                    )?;
                    state.apply_event(&ev)?;
                }
            }
        }
        if !internal_tags.is_empty() {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "darktable|*".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: format!(
                    "stripped {} internal darktable|* tag(s) from canonical keywords and preserved in passthrough",
                    internal_tags.len()
                ),
            });
        }

        // Build master + duplicate variants
        for row in rows {
            let is_master = row.version == 0;
            let vid = if is_master {
                VariantId::master()
            } else {
                VariantId::parse(&format!("dt-v{:02}", row.version))?
            };
            let v_xmp = if is_master {
                master_sidecar.as_ref().map(|(_, _, s)| s.clone())
            } else {
                let (stem, ext) = rel_path.stem_and_ext();
                let dup_rel = if ext.is_empty() {
                    RelPath::parse(&format!("{stem}_{:02}.xmp", row.version))?
                } else {
                    RelPath::parse(&format!("{stem}_{:02}.{ext}.xmp", row.version))?
                };
                let dup_disk = ep_dir.join(dup_rel.as_str());
                if dup_disk.is_file() {
                    let xml = read_limited_string(&dup_disk, "XMP", DEFAULT_MAX_XMP_BYTES)?;
                    Some(XmpSidecar::parse(&xml)?)
                } else {
                    None
                }
            };

            let mut variant = Variant {
                id: vid.clone(),
                name: if is_master {
                    None
                } else {
                    row.version_name
                        .clone()
                        .or_else(|| Some(format!("version {:02}", row.version)))
                },
                is_master,
                look_profile_id: v_xmp.as_ref().and_then(|s| s.look_profile_id.clone()),
                edit_delta: v_xmp
                    .as_ref()
                    .and_then(|s| s.edit_delta.clone())
                    .unwrap_or_default(),
                foreign_passthrough: BTreeMap::new(),
            };

            if is_master && !dt_codes.is_empty() {
                variant.foreign_passthrough.insert(
                    PASSTHROUGH_DT_COLORLABELS_KEY.to_owned(),
                    serde_json::to_string(&dt_codes)?,
                );
            }
            if is_master && !internal_tags.is_empty() {
                variant.foreign_passthrough.insert(
                    PASSTHROUGH_DT_INTERNAL_TAGS_KEY.to_owned(),
                    serde_json::to_string(&internal_tags)?,
                );
            }
            if let Some(hist_rows) = db_history.get(&row.id)
                && !hist_rows.is_empty()
            {
                variant.foreign_passthrough.insert(
                    PASSTHROUGH_DT_DB_HISTORY_KEY.to_owned(),
                    serde_json::to_string(hist_rows)?,
                );
            }
            if let Some(ref sc) = v_xmp {
                if let Some(snap) = DarktableHistorySnapshot::from_sidecar(sc) {
                    variant.foreign_passthrough.insert(
                        PASSTHROUGH_DARKTABLE_KEY.to_owned(),
                        serde_json::to_string(&snap)?,
                    );
                }
                if let Some(env) = XmpForeignEnvelope::from_sidecar(sc)
                    && !env.is_empty()
                {
                    variant.foreign_passthrough.insert(
                        PASSTHROUGH_XMP_FOREIGN_KEY.to_owned(),
                        serde_json::to_string(&env)?,
                    );
                }
            }
            if variant
                .foreign_passthrough
                .contains_key(PASSTHROUGH_DARKTABLE_KEY)
                || variant
                    .foreign_passthrough
                    .contains_key(PASSTHROUGH_DT_DB_HISTORY_KEY)
            {
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "darktable:history".to_owned(),
                    asset_id: Some(asset_id),
                    path: Some(rel_path.to_string()),
                    message: "preserved darktable history/iop_order* verbatim".to_owned(),
                });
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
            film_roll_items
                .entry(film_id)
                .or_default()
                .push(VariantRef {
                    asset_id,
                    variant_id: vid,
                });
        }

        report.assets_processed += 1;
        report.assets_created += 1;
    }

    if opts.policy.folders_vs_collections == FolderCollectionPolicy::MirrorFoldersAsCollections {
        for (idx, (film_id, items)) in film_roll_items.into_iter().enumerate() {
            let folder_name = film_rolls
                .get(&film_id)
                .and_then(|p| Path::new(p).file_name())
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("film-roll")
                .to_owned();
            let cid = CollectionId::parse(&format!("dt-filmroll-{film_id}"))?;
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::UpsertCollection {
                    id: cid.clone(),
                    name: folder_name,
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

fn load_dt_film_rolls(conn: &Connection) -> Result<BTreeMap<i64, String>> {
    let mut out = BTreeMap::new();
    let mut stmt = conn
        .prepare("SELECT id, folder FROM film_rolls")
        .map_err(|e| CatalogError::Io(format!("query film_rolls: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| CatalogError::Io(format!("read film_rolls: {e}")))?;
    for r in rows {
        let (id, folder) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.insert(id, folder);
    }
    Ok(out)
}

fn load_dt_images(conn: &Connection) -> Result<Vec<DtImageRow>> {
    let cols = sqlite_table_columns(conn, "images");
    let has_rating = cols.contains("rating");
    let has_version_name = cols.contains("version_name");
    let has_makers = cols.contains("maker_id") && sqlite_table_exists(conn, "makers");
    let has_models = cols.contains("model_id") && sqlite_table_exists(conn, "models");
    let lens_table = if cols.contains("lens_id") && sqlite_table_exists(conn, "lens") {
        Some("lens")
    } else if cols.contains("lens_id") && sqlite_table_exists(conn, "lenses") {
        Some("lenses")
    } else {
        None
    };
    let sel_maker = if cols.contains("maker") {
        "i.maker"
    } else if has_makers {
        "mk.name"
    } else {
        "NULL"
    };
    let sel_model = if cols.contains("model") {
        "i.model"
    } else if has_models {
        "md.name"
    } else {
        "NULL"
    };
    let sel_lens = if cols.contains("lens") {
        "i.lens"
    } else if lens_table.is_some() {
        "ln.name"
    } else {
        "NULL"
    };
    let join_makers = if !cols.contains("maker") && has_makers {
        "LEFT JOIN makers mk ON mk.id = i.maker_id"
    } else {
        ""
    };
    let join_models = if !cols.contains("model") && has_models {
        "LEFT JOIN models md ON md.id = i.model_id"
    } else {
        ""
    };
    let join_lenses = match lens_table {
        Some(tbl) if !cols.contains("lens") => format!("LEFT JOIN {tbl} ln ON ln.id = i.lens_id"),
        _ => String::new(),
    };
    let sel_ori = if cols.contains("orientation") {
        "i.orientation"
    } else {
        "NULL"
    };
    let sel_lon = if cols.contains("longitude") {
        "i.longitude"
    } else {
        "NULL"
    };
    let sel_lat = if cols.contains("latitude") {
        "i.latitude"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT i.id, i.film_id, i.filename, i.version, i.flags, {}, {}, {sel_maker}, {sel_model}, {sel_lens}, {sel_ori}, {sel_lon}, {sel_lat}, {}
         FROM images i {join_makers} {join_models} {join_lenses}
         ORDER BY i.id ASC",
        if has_rating { "i.rating" } else { "NULL" },
        if cols.contains("datetime_taken") { "i.datetime_taken" } else { "NULL" },
        if has_version_name { "i.version_name" } else { "NULL" },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query images: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(DtImageRow {
                id: row.get(0)?,
                film_id: row.get(1)?,
                filename: row.get(2)?,
                version: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                flags: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                rating: row.get(5)?,
                datetime_taken: match row.get_ref(6)? {
                    rusqlite::types::ValueRef::Null => None,
                    rusqlite::types::ValueRef::Text(b) => String::from_utf8(b.to_vec()).ok(),
                    rusqlite::types::ValueRef::Integer(i) => {
                        // Upstream darktable (`src/common/datetime.c`, `DT_DATETIME_ORIGIN = 0001-01-01 00:00:00.000`)
                        // stores `datetime_taken` as microseconds (`GTimeSpan`) since `0001-01-01T00:00:00Z` (`0` = unset).
                        const DT_DATETIME_UNIX_OFFSET_SECS: i64 = 62_135_596_800;
                        if i <= 0 {
                            None
                        } else if i >= 10_000_000_000_000_000 {
                            Some(unix_secs_to_iso8601(
                                i.div_euclid(1_000_000) - DT_DATETIME_UNIX_OFFSET_SECS,
                            ))
                        } else if i > 100_000_000_000 {
                            Some(unix_secs_to_iso8601(i / 1_000_000))
                        } else if i > 100_000_000 {
                            Some(unix_secs_to_iso8601(i))
                        } else {
                            Some(i.to_string())
                        }
                    }
                    rusqlite::types::ValueRef::Real(f) => Some(f.to_string()),
                    rusqlite::types::ValueRef::Blob(_) => None,
                },
                maker: row.get(7)?,
                model: row.get(8)?,
                lens: row.get(9)?,
                orientation: row.get(10)?,
                longitude: row.get(11)?,
                latitude: row.get(12)?,
                version_name: row.get(13)?,
            })
        })
        .map_err(|e| CatalogError::Io(format!("read images: {e}")))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| CatalogError::Io(e.to_string()))?);
    }
    Ok(out)
}

fn load_dt_color_labels(conn: &Connection) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut out: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "color_labels") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT imgid, color FROM color_labels ORDER BY imgid, color")
        .map_err(|e| CatalogError::Io(format!("query color_labels: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (imgid, color) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.entry(imgid).or_default().push(color);
    }
    Ok(out)
}

fn load_dt_tags(
    data_conn: Option<&Connection>,
    lib_conn: &Connection,
) -> Result<BTreeMap<i64, String>> {
    let mut out = BTreeMap::new();
    for conn in data_conn.into_iter().chain(std::iter::once(lib_conn)) {
        if sqlite_table_exists(conn, "tags") {
            let mut stmt = conn
                .prepare("SELECT id, name FROM tags")
                .map_err(|e| CatalogError::Io(format!("query tags: {e}")))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| CatalogError::Io(e.to_string()))?;
            for r in rows {
                let (id, name) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
                out.entry(id).or_insert(name);
            }
            if !out.is_empty() {
                break;
            }
        }
    }
    Ok(out)
}

fn load_dt_tagged_images(conn: &Connection) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut out: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "tagged_images") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT imgid, tagid FROM tagged_images ORDER BY imgid, tagid")
        .map_err(|e| CatalogError::Io(format!("query tagged_images: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (imgid, tagid) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.entry(imgid).or_default().push(tagid);
    }
    Ok(out)
}

fn load_dt_history(conn: &Connection) -> Result<BTreeMap<i64, Vec<DtDbHistoryRow>>> {
    let mut out: BTreeMap<i64, Vec<DtDbHistoryRow>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "history") {
        return Ok(out);
    }
    let cols = sqlite_table_columns(conn, "history");
    let sel_params = if cols.contains("op_params") {
        "op_params"
    } else if cols.contains("params") {
        "params"
    } else {
        "X''"
    };
    let sel_mp = if cols.contains("multi_priority") {
        "multi_priority"
    } else {
        "0"
    };
    let sel_mn = if cols.contains("multi_name") {
        "multi_name"
    } else {
        "''"
    };
    let sql = format!(
        "SELECT imgid, num, module, operation, enabled, {sel_params}, {sel_mp}, {sel_mn} FROM history ORDER BY imgid, num"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query history: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            let blob: Vec<u8> = row.get::<_, Option<Vec<u8>>>(5)?.unwrap_or_default();
            Ok((
                row.get::<_, i64>(0)?,
                DtDbHistoryRow {
                    num: row.get(1)?,
                    module: row.get(2)?,
                    operation: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    enabled: row.get(4)?,
                    op_params_hex: encode_hex(&blob),
                    multi_priority: row.get(6)?,
                    multi_name: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                },
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (imgid, h) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        out.entry(imgid).or_default().push(h);
    }
    Ok(out)
}

#[derive(Debug, Default)]
struct DtMetaText {
    title: Option<String>,
    description: Option<String>,
    creator: Vec<String>,
    rights: Option<String>,
}

fn load_dt_metadata(conn: &Connection) -> Result<BTreeMap<i64, DtMetaText>> {
    let mut out: BTreeMap<i64, DtMetaText> = BTreeMap::new();
    if !sqlite_table_exists(conn, "meta_data") {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare("SELECT id, key, value FROM meta_data")
        .map_err(|e| CatalogError::Io(format!("query meta_data: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| CatalogError::Io(e.to_string()))?;
    for r in rows {
        let (id, key, val) = r.map_err(|e| CatalogError::Io(e.to_string()))?;
        let trimmed = val.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry = out.entry(id).or_default();
        // darktable meta_data keys: 0 = creator, 1 = publisher, 2 = title, 3 = description, 4 = rights
        match key {
            0 => entry.creator.push(trimmed.to_owned()),
            2 => entry.title = Some(trimmed.to_owned()),
            3 => entry.description = Some(trimmed.to_owned()),
            4 => entry.rights = Some(trimmed.to_owned()),
            _ => {}
        }
    }
    Ok(out)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn decorate_darktable_sidecar(
    asset: &Asset,
    variant: &Variant,
    sidecar: &mut XmpSidecar,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    sidecar
        .namespaces
        .entry("darktable".to_owned())
        .or_insert_with(|| NS_DARKTABLE.to_owned());

    // 1. Flag::Reject -> xmp:Rating = -1 (darktable convention)
    if asset.metadata.flag == Flag::Reject
        && (sidecar.metadata.rating == Rating::UNRATED
            || sidecar.metadata.rating == Rating::REJECTED)
    {
        sidecar.metadata.rating = Rating::REJECTED;
    }

    // 2. Restore darktable:history / iop_order* / masks_history verbatim if present
    if let Some(raw_dt) = variant.foreign_passthrough.get(PASSTHROUGH_DARKTABLE_KEY)
        && let Ok(snap) = serde_json::from_str::<DarktableHistorySnapshot>(raw_dt)
    {
        snap.apply_to_sidecar(sidecar);
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "darktable:history".to_owned(),
            asset_id: Some(asset.id),
            path: None,
            message: "restored verbatim darktable:history / iop_order* onto sidecar".to_owned(),
        });
    } else if !variant.edit_delta.is_empty() {
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Approximate,
            field: "mudroom:EditDelta".to_owned(),
            asset_id: Some(asset.id),
            path: None,
            message: "exported mudroom:EditDelta alongside sidecar without synthesizing binary darktable:history iop blobs".to_owned(),
        });
    }

    // 3. Multi-color darktable:colorlabels (respecting canonical clears/changes!)
    let sidecar_codes = extract_darktable_color_codes(sidecar);
    remove_foreign_children(sidecar, NS_DARKTABLE, "colorlabels");
    if let Some(ref lbl) = sidecar.metadata.color_label {
        let preserved_codes: Vec<u8> = variant
            .foreign_passthrough
            .get(PASSTHROUGH_DT_COLORLABELS_KEY)
            .and_then(|raw| serde_json::from_str::<Vec<u8>>(raw).ok())
            .filter(|v| !v.is_empty())
            .unwrap_or(sidecar_codes);
        let codes: Vec<u8> = if !preserved_codes.is_empty()
            && darktable_color_from_code(i64::from(preserved_codes[0]))
                .is_some_and(|first| first.canonical_key() == lbl.canonical_key())
        {
            preserved_codes
        } else {
            darktable_code_from_color(lbl).into_iter().collect()
        };
        if !codes.is_empty() {
            sidecar
                .foreign_children
                .push(render_darktable_colorlabels_xml(&codes));
        }
    }

    // 4. Restore internal darktable|* tags if originally stripped
    if let Some(raw_int) = variant
        .foreign_passthrough
        .get(PASSTHROUGH_DT_INTERNAL_TAGS_KEY)
        && let Ok(tags) = serde_json::from_str::<Vec<String>>(raw_int)
    {
        for t in tags {
            if let Ok(tp) = TagPath::parse(&t) {
                sidecar.metadata.tags.insert(tp);
            }
        }
    }

    if opts.include_lossless_diagnostics && !sidecar.metadata.tags.is_empty() {
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Lossless,
            field: "lr:hierarchicalSubject".to_owned(),
            asset_id: Some(asset.id),
            path: None,
            message: "exported darktable hierarchical tags".to_owned(),
        });
    }

    Ok(())
}

fn export_darktable_dir(
    catalog: &CatalogState,
    dir: Option<&Path>,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let mut dt_opts = opts.clone();
    if dt_opts.sidecar_naming == SidecarNaming::Auto
        && dt_opts.policy.sidecar_naming == SidecarNaming::Auto
    {
        dt_opts.sidecar_naming = SidecarNaming::FileWithExt;
    }

    let written_master = export_assets_to_xmp_dir(
        catalog,
        dir,
        &dt_opts,
        true,
        |asset, sidecar, rep| {
            if dt_opts.policy.virtual_copies == VirtualCopyPolicy::MultiVariant
                && sidecar.variants.len() > 1
            {
                sidecar.variants.retain(|v| v.is_master);
            }
            let master = asset
                .variants
                .values()
                .find(|v| v.is_master)
                .or_else(|| asset.variants.values().next())
                .cloned()
                .unwrap_or_else(Variant::master);
            decorate_darktable_sidecar(asset, &master, sidecar, &dt_opts, rep)
        },
        report,
    )?;

    // Export non-master virtual copies as `<stem>_NN.<ext>.xmp` when MultiVariant is active.
    if dt_opts.policy.virtual_copies == VirtualCopyPolicy::MultiVariant {
        let mut used_paths: BTreeSet<RelPath> =
            written_master.into_iter().map(|(r, _)| r).collect();
        for asset in catalog.active_assets() {
            let rel = asset_export_rel_path(&asset)?;
            let (stem, ext) = rel.stem_and_ext();
            let parent = rel.parent_dir();
            let sep = if parent.is_empty() { "" } else { "/" };
            let mut dup_idx = 1usize;
            for variant in asset.variants.values().filter(|v| !v.is_master) {
                let dup_rel = loop {
                    let dup_name = if ext.is_empty() {
                        format!("{parent}{sep}{stem}_{dup_idx:02}.xmp")
                    } else {
                        format!("{parent}{sep}{stem}_{dup_idx:02}.{ext}.xmp")
                    };
                    dup_idx += 1;
                    let cand = RelPath::parse(&dup_name)?;
                    if used_paths.insert(cand.clone()) {
                        break cand;
                    }
                };
                let mut sidecar = XmpSidecar::from_asset(&asset);
                sidecar.variants = vec![variant.clone()];
                sidecar.edit_delta =
                    (!variant.edit_delta.is_empty()).then(|| variant.edit_delta.clone());
                sidecar.look_profile_id = variant.look_profile_id.clone();
                if let Some(raw_env) = variant.foreign_passthrough.get(PASSTHROUGH_XMP_FOREIGN_KEY)
                    && let Ok(env) = serde_json::from_str::<XmpForeignEnvelope>(raw_env)
                {
                    env.apply_to_sidecar(&mut sidecar);
                }
                if asset.metadata.iptc != Default::default() {
                    apply_iptc_to_sidecar(&asset.metadata.iptc, &mut sidecar);
                }
                decorate_darktable_sidecar(&asset, variant, &mut sidecar, &dt_opts, report)?;
                let xml = sidecar.to_xml_string()?;
                if !dt_opts.dry_run
                    && let Some(root) = dir
                {
                    write_atomic(&root.join(dup_rel.as_str()), xml.as_bytes())?;
                }
                report.sidecars_written += 1;
            }
        }
    }

    Ok(())
}

fn decode_hex(hex: &str) -> Result<Vec<u8>> {
    let trimmed = hex.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err(CatalogError::invalid_field(
            "darktable:op_params_hex",
            format!("odd-length hex payload ({} bytes)", trimmed.len()),
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        if !pair.iter().all(u8::is_ascii_hexdigit) {
            return Err(CatalogError::invalid_field(
                "darktable:op_params_hex",
                format!("invalid hex byte '{}'", String::from_utf8_lossy(pair)),
            ));
        }
        let s = std::str::from_utf8(pair).map_err(|_| {
            CatalogError::invalid_field("darktable:op_params_hex", "non-UTF8 hex nibble")
        })?;
        let b = u8::from_str_radix(s, 16).map_err(|_| {
            CatalogError::invalid_field(
                "darktable:op_params_hex",
                format!("invalid hex byte '{s}'"),
            )
        })?;
        out.push(b);
    }
    Ok(out)
}

fn export_darktable_db_copy(
    catalog: &CatalogState,
    db_path: &Path,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let assets = catalog.active_assets();
    report.assets_processed = assets.len();

    let backup = write_sqlite_copy_verified(db_path, opts.dry_run, |conn| {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS film_rolls (id INTEGER PRIMARY KEY, folder TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS images (
                 id INTEGER PRIMARY KEY, film_id INTEGER NOT NULL, filename TEXT NOT NULL,
                 version INTEGER NOT NULL DEFAULT 0, flags INTEGER NOT NULL DEFAULT 0,
                 rating INTEGER, datetime_taken TEXT, maker TEXT, model TEXT, lens TEXT,
                 orientation INTEGER, longitude REAL, latitude REAL, version_name TEXT
             );
             CREATE TABLE IF NOT EXISTS color_labels (imgid INTEGER NOT NULL, color INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS tags (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
             CREATE TABLE IF NOT EXISTS tagged_images (imgid INTEGER NOT NULL, tagid INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS meta_data (id INTEGER NOT NULL, key INTEGER NOT NULL, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS history (
                 imgid INTEGER NOT NULL, num INTEGER NOT NULL, module INTEGER NOT NULL,
                 operation TEXT, enabled INTEGER NOT NULL, op_params BLOB,
                 multi_priority INTEGER NOT NULL, multi_name TEXT
             );",
        )
        .map_err(|e| CatalogError::Io(format!("create darktable schema: {e}")))?;

        let mut film_ids: BTreeMap<String, i64> = BTreeMap::new();
        let mut tag_ids: BTreeMap<String, i64> = BTreeMap::new();
        let mut next_img_id = 1i64;

        for asset in &assets {
            let rel = asset_export_rel_path(asset)?;
            let folder_str = asset
                .locations
                .first()
                .map(|l| {
                    let base = crate::common::file_uri_to_local_string(&l.endpoint_uri);
                    let pd = rel.parent_dir();
                    if pd.is_empty() {
                        base
                    } else {
                        format!("{}/{pd}", base.trim_end_matches('/'))
                    }
                })
                .unwrap_or_else(|| ".".to_owned());
            let fid = if let Some(&id) = film_ids.get(&folder_str) {
                id
            } else {
                let id = (film_ids.len() as i64) + 1;
                conn.execute(
                    "INSERT INTO film_rolls (id, folder) VALUES (?1, ?2)",
                    params![id, folder_str],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;
                film_ids.insert(folder_str, id);
                id
            };

            let default_master = Variant::master();
            let mut variants: Vec<&Variant> = asset.variants.values().collect();
            if variants.is_empty() {
                variants.push(&default_master);
            }
            variants.sort_by_key(|v| (!v.is_master, v.id.as_str().to_owned()));

            let base_rating = if asset.metadata.flag == Flag::Reject
                && (asset.metadata.rating == Rating::UNRATED
                    || asset.metadata.rating == Rating::REJECTED)
            {
                -1i64
            } else {
                i64::from(asset.metadata.rating.as_i8())
            };
            let base_flags = if base_rating < 0 {
                8i64
            } else {
                base_rating & 7
            };

            for (v_idx, var) in variants.into_iter().enumerate() {
                let img_id = next_img_id;
                next_img_id += 1;
                let version = if var.is_master { 0i64 } else { v_idx as i64 };
                conn.execute(
                    "INSERT INTO images (id, film_id, filename, version, flags, rating, datetime_taken, maker, model, lens, orientation, longitude, latitude, version_name)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        img_id,
                        fid,
                        rel.file_name(),
                        version,
                        base_flags,
                        base_rating,
                        asset.metadata.capture_time,
                        asset.metadata.camera_make,
                        asset.metadata.camera_model,
                        asset.metadata.lens,
                        asset.metadata.orientation.map(|o| i64::from(o.as_u8())),
                        asset.metadata.gps.map(|g| g.longitude),
                        asset.metadata.gps.map(|g| g.latitude),
                        var.name,
                    ],
                )
                .map_err(|e| CatalogError::Io(e.to_string()))?;

                let preserved_codes: Vec<u8> = var
                    .foreign_passthrough
                    .get(PASSTHROUGH_DT_COLORLABELS_KEY)
                    .and_then(|raw| serde_json::from_str::<Vec<u8>>(raw).ok())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_default();
                let codes: Vec<u8> = if let Some(ref lbl) = asset.metadata.color_label {
                    if !preserved_codes.is_empty()
                        && darktable_color_from_code(i64::from(preserved_codes[0]))
                            .is_some_and(|first| first.canonical_key() == lbl.canonical_key())
                    {
                        preserved_codes
                    } else {
                        darktable_code_from_color(lbl).into_iter().collect()
                    }
                } else {
                    Vec::new()
                };
                for c in codes {
                    conn.execute(
                        "INSERT INTO color_labels (imgid, color) VALUES (?1, ?2)",
                        params![img_id, i64::from(c)],
                    )
                    .map_err(|e| CatalogError::Io(e.to_string()))?;
                }

                let mut tag_strs: BTreeSet<String> = asset
                    .metadata
                    .tags
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                if let Some(raw_int) = var
                    .foreign_passthrough
                    .get(PASSTHROUGH_DT_INTERNAL_TAGS_KEY)
                    && let Ok(int_tags) = serde_json::from_str::<Vec<String>>(raw_int)
                {
                    tag_strs.extend(int_tags);
                }
                for tstr in tag_strs {
                    let tid = if let Some(&id) = tag_ids.get(&tstr) {
                        id
                    } else {
                        let id = (tag_ids.len() as i64) + 1;
                        conn.execute(
                            "INSERT INTO tags (id, name) VALUES (?1, ?2)",
                            params![id, tstr],
                        )
                        .map_err(|e| CatalogError::Io(e.to_string()))?;
                        tag_ids.insert(tstr, id);
                        id
                    };
                    conn.execute(
                        "INSERT INTO tagged_images (imgid, tagid) VALUES (?1, ?2)",
                        params![img_id, tid],
                    )
                    .map_err(|e| CatalogError::Io(e.to_string()))?;
                }

                if let Some(raw_hist) = var.foreign_passthrough.get(PASSTHROUGH_DT_DB_HISTORY_KEY)
                    && let Ok(hist_rows) = serde_json::from_str::<Vec<DtDbHistoryRow>>(raw_hist)
                {
                    for h in hist_rows {
                        let blob = decode_hex(&h.op_params_hex)?;
                        conn.execute(
                            "INSERT INTO history (imgid, num, module, operation, enabled, op_params, multi_priority, multi_name)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            params![
                                img_id,
                                h.num,
                                h.module,
                                h.operation,
                                h.enabled,
                                blob,
                                h.multi_priority,
                                h.multi_name,
                            ],
                        )
                        .map_err(|e| CatalogError::Io(e.to_string()))?;
                    }
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: "darktable:db_history".to_owned(),
                        asset_id: Some(asset.id),
                        path: Some(rel.to_string()),
                        message: "exported preserved darktable SQLite history rows verbatim"
                            .to_owned(),
                    });
                } else if !var.edit_delta.is_empty() {
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: "darktable:db_history".to_owned(),
                        asset_id: Some(asset.id),
                        path: Some(rel.to_string()),
                        message: "omitted EditDelta synthesis in darktable SQLite history table (no binary iop rows present)".to_owned(),
                    });
                }

                if let Some(ref title) = asset.metadata.title {
                    conn.execute(
                        "INSERT INTO meta_data (id, key, value) VALUES (?1, 2, ?2)",
                        params![img_id, title],
                    )
                    .map_err(|e| CatalogError::Io(e.to_string()))?;
                }
                if let Some(ref desc) = asset.metadata.description {
                    conn.execute(
                        "INSERT INTO meta_data (id, key, value) VALUES (?1, 3, ?2)",
                        params![img_id, desc],
                    )
                    .map_err(|e| CatalogError::Io(e.to_string()))?;
                }
                for c in &asset.metadata.creator {
                    conn.execute(
                        "INSERT INTO meta_data (id, key, value) VALUES (?1, 0, ?2)",
                        params![img_id, c],
                    )
                    .map_err(|e| CatalogError::Io(e.to_string()))?;
                }
                if let Some(ref rights) = asset.metadata.rights {
                    conn.execute(
                        "INSERT INTO meta_data (id, key, value) VALUES (?1, 4, ?2)",
                        params![img_id, rights],
                    )
                    .map_err(|e| CatalogError::Io(e.to_string()))?;
                }
            }
            report.assets_updated += 1;
        }
        Ok(())
    })?;

    if let Some(bak) = backup {
        report.warnings.push(format!(
            "backed up existing darktable database to '{}'",
            bak.display()
        ));
    }
    Ok(())
}
