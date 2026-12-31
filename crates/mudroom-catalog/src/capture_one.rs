use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use libimg_core::ResourceBudget;
use libimg_io::{
    ByteSource, EipEntryRole, FileSource, SliceSource, ZipArchiveIndex, ZipCompression,
    ZipEntrySpan, ZipInspectOptions,
    deflate::{crc32, decompress_deflate_bounded},
    inspect_zip_bytes, inspect_zip_source_with_options,
};
use mudroom_core::{AssetId, RelPath};
use roxmltree::{Document, ParsingOptions};
use rusqlite::{Connection, params};

use crate::{
    adapter::{
        CaptureOnePickMapping, CatalogExporter, CatalogImporter, ConversionDirection,
        ConversionReport, ExportOptions, ExportTarget, FidelityTier, FieldDiagnostic,
        FolderCollectionPolicy, ImportOptions, ImportOutput, ImportSource, ParametricEditPolicy,
        VirtualCopyPolicy,
    },
    common::{
        ImportedAssetInfo, apply_sidecar_to_state, asset_export_rel_path, coredata_to_iso8601,
        dir_endpoint_uri, export_assets_to_xmp_dir, file_uri_to_local_string, hash_file_blake3,
        load_best_sidecar_for_asset, make_event, mark_asset_surrogate,
        normalize_color_label_for_policy, now_unix_ms, offline_surrogate_id, open_sqlite_readonly,
        probe_xmp_paired_media, sanitize_rel_path, sqlite_table_columns, sqlite_table_exists,
        write_sqlite_copy_verified,
    },
    crdt::{CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        Asset, AssetKey, CollectionId, CollectionKind, CollectionRole, ColorLabel, CropRect,
        EditDelta, Flag, LocationBinding, PairKey, PairKind, Rating, SmartPredicate, TagPath,
        Variant, VariantId, VariantRef,
    },
    xmp::{DEFAULT_MAX_XMP_BYTES, XmpSidecar, escape_xml_attr},
};

const MAX_EIP_XML_BYTES: usize = DEFAULT_MAX_XMP_BYTES;
const MAX_EIP_DEFLATE_RAW_BYTES: usize = 512 * 1024 * 1024;

/// Bidirectional adapter for **Capture One / Phase One** (`.cocatalogdb`, `.cosessiondb`, `.cos`, `.eip`, `<stem>.xmp`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CaptureOneAdapter;

impl CatalogImporter for CaptureOneAdapter {
    fn format_id(&self) -> &'static str {
        "capture_one"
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
                if name.to_ascii_lowercase().ends_with(".eip") {
                    return import_eip_bytes(name, data, opts, &mut report);
                }
                if name.to_ascii_lowercase().ends_with(".cos") {
                    let xml = std::str::from_utf8(data).map_err(|e| {
                        CatalogError::InvalidXml(format!(".cos must be UTF-8: {e}"))
                    })?;
                    return import_single_cos_xml(name, xml, opts, &mut report);
                }
                Err(CatalogError::invalid_field(
                    "source",
                    "capture_one Bytes import supports .eip or .cos payloads",
                ))
            }
            ImportSource::Path(path) => {
                if !path.exists() {
                    return Err(CatalogError::NotFound(format!(
                        "Capture One source '{}' does not exist",
                        path.display()
                    )));
                }
                if path.is_file() {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_default();
                    match ext.as_str() {
                        "cocatalogdb" | "cosessiondb" => {
                            let (conn, _guard) =
                                open_sqlite_readonly(path, opts.ignore_locks, &mut report)?;
                            import_c1_db_conn(&conn, path, opts, &mut report)
                        }
                        "eip" => import_eip_file(path, opts, &mut report),
                        "cos" => {
                            let xml = read_limited_string(path, "COS", MAX_EIP_XML_BYTES)?;
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "settings.cos".to_owned());
                            import_single_cos_xml(&name, &xml, opts, &mut report)
                        }
                        _ => Err(CatalogError::invalid_field(
                            "source",
                            format!(
                                "unsupported Capture One file '{}'; expected .cocatalogdb, .cosessiondb, .eip, or .cos",
                                path.display()
                            ),
                        )),
                    }
                } else {
                    if let Some(db_path) = find_c1_db_in_dir(path)? {
                        let (conn, _guard) =
                            open_sqlite_readonly(&db_path, opts.ignore_locks, &mut report)?;
                        import_c1_db_conn(&conn, &db_path, opts, &mut report)
                    } else {
                        import_c1_session_or_dir(path, opts, &mut report)
                    }
                }
            }
            ImportSource::Sidecars(_) | ImportSource::Uri(_) => Err(CatalogError::invalid_field(
                "source",
                "capture_one adapter requires a local Path or .eip/.cos Bytes payload",
            )),
        }
    }
}

impl CatalogExporter for CaptureOneAdapter {
    fn format_id(&self) -> &'static str {
        "capture_one"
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
                let _ = export_c1_xmp_dir(catalog, None, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(path) if is_eip_path(path) => Err(CatalogError::invalid_field(
                "target",
                "exporting .eip archives is not supported; export to a .cocatalogdb, .cos, or session directory",
            )),
            ExportTarget::Path(path) if is_c1_db_path(path) => {
                if !opts.allow_db_copy_write && !dry_run {
                    return Err(CatalogError::Conflict(
                        "direct .cocatalogdb/.cosessiondb SQLite export requires ExportOptions::allow_db_copy_write = true (preview with --dry-run first)".to_owned(),
                    ));
                }
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_c1_db_copy(catalog, path, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(path) if is_cos_path(path) => {
                if !opts.allow_db_copy_write && !dry_run {
                    return Err(CatalogError::Conflict(
                        "direct .cos export requires ExportOptions::allow_db_copy_write = true (preview with --dry-run first)".to_owned(),
                    ));
                }
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                export_single_cos_file(catalog, path, &eff, &mut report)?;
                Ok(report)
            }
            ExportTarget::Path(dir) => {
                let mut eff = opts.clone();
                eff.dry_run = dry_run;
                let _ = export_c1_xmp_dir(catalog, Some(dir), &eff, &mut report)?;
                if opts.allow_db_copy_write {
                    export_c1_cos_tree(catalog, dir, &eff, &mut report)?;
                }
                Ok(report)
            }
            ExportTarget::Uri(_) => Err(CatalogError::invalid_field(
                "target",
                "capture_one adapter expects a local Path or DryRun target",
            )),
        }
    }
}

fn is_eip_path(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("eip"))
}

fn is_c1_db_path(p: &Path) -> bool {
    p.extension().is_some_and(|e| {
        e.eq_ignore_ascii_case("cocatalogdb") || e.eq_ignore_ascii_case("cosessiondb")
    })
}

fn is_cos_path(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cos"))
}

fn find_c1_db_in_dir(dir: &Path) -> Result<Option<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_file() && is_c1_db_path(&p) {
            found.push(p);
        }
    }
    found.sort();
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.into_iter().next()),
        n => Err(CatalogError::Conflict(format!(
            "found {n} Capture One databases in '{}'; specify the target .cocatalogdb/.cosessiondb path explicitly",
            dir.display()
        ))),
    }
}

/// Maps Capture One 7-color palette (`0..=7`) to canonical `ColorLabel` (`docs/ADAPTERS.md`).
pub fn capture_one_color_from_code(code: i64) -> Option<ColorLabel> {
    let name = match code {
        1 => "Red",
        2 => "Orange",
        3 => "Yellow",
        4 => "Green",
        5 => "Blue",
        6 => "Pink",
        7 => "Purple",
        _ => return None,
    };
    ColorLabel::parse(name).ok()
}

/// Maps canonical `ColorLabel` back to Capture One 7-color numeric code (`0..=7`).
pub fn capture_one_code_from_color(label: &ColorLabel) -> Option<u8> {
    match label.canonical_key().as_str() {
        "red" => Some(1),
        "orange" => Some(2),
        "yellow" => Some(3),
        "green" => Some(4),
        "blue" => Some(5),
        "pink" => Some(6),
        "purple" => Some(7),
        _ => None,
    }
}

fn infer_c1_flag(
    explicit_flag: Flag,
    rel_path: &RelPath,
    color_code: Option<i64>,
    mapping: CaptureOnePickMapping,
) -> (Flag, Option<&'static str>) {
    if explicit_flag != Flag::None {
        return (explicit_flag, None);
    }
    if mapping == CaptureOnePickMapping::ExplicitFlagOnly {
        return (Flag::None, None);
    }

    let parent_dir = rel_path.parent_dir();
    let in_selects = parent_dir
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case("Selects"));
    let in_trash = parent_dir
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case("Trash"));

    if in_trash {
        return (Flag::Reject, Some("Session Trash folder -> Flag::Reject"));
    }
    if in_selects {
        return (Flag::Pick, Some("Session Selects folder -> Flag::Pick"));
    }
    if mapping == CaptureOnePickMapping::SelectsAndGreenColorTag && color_code == Some(4) {
        return (
            Flag::Pick,
            Some("Capture One Green color tag (4) -> Flag::Pick"),
        );
    }
    (Flag::None, None)
}

/// Parsed `.cos` XML sidecar adjustments.
#[derive(Debug, Clone, Default)]
struct ParsedCos {
    rating: Option<Rating>,
    color_code: Option<i64>,
    edit_delta: EditDelta,
    has_layers_or_masks: bool,
    raw_xml: String,
}

fn parse_cos_xml(xml: &str) -> Result<ParsedCos> {
    if xml.len() > MAX_EIP_XML_BYTES {
        return Err(CatalogError::PayloadTooLarge {
            kind: "COS".to_owned(),
            bytes: xml.len(),
            max_bytes: MAX_EIP_XML_BYTES,
        });
    }
    let doc = Document::parse_with_options(
        xml,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 500_000,
        },
    )
    .map_err(|e| CatalogError::InvalidXml(format!("invalid .cos XML: {e}")))?;

    let mut out = ParsedCos {
        raw_xml: xml.to_owned(),
        ..Default::default()
    };
    let mut crop_vals: [Option<f64>; 4] = [None; 4];

    for node in doc.descendants().filter(|n| n.is_element()) {
        let name = node.tag_name().name();
        if matches!(name, "LAYER" | "MASK" | "Mask" | "Layer" | "AL" | "LCC") {
            out.has_layers_or_masks = true;
        }
        if name == "E"
            && let (Some(k), Some(v)) = (node.attribute("K"), node.attribute("V"))
        {
            if node.ancestors().any(|a| {
                a.is_element()
                    && matches!(
                        a.tag_name().name(),
                        "LAYER" | "MASK" | "Mask" | "Layer" | "AL" | "LCC"
                    )
            }) {
                continue;
            }
            let trimmed = v.trim();
            match k {
                "Rating" => {
                    if let Ok(r) = trimmed.parse::<i8>()
                        && (0..=5).contains(&r)
                    {
                        out.rating = Some(Rating::new(r)?);
                    }
                }
                "ColorTag" | "ColorTagIndex" => {
                    if let Ok(c) = trimmed.parse::<i64>() {
                        out.color_code = Some(c);
                    }
                }
                "Exposure" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.ev_delta = Some(f);
                    }
                }
                "ColorBalanceKelvin" | "Kelvin" | "WhiteBalanceTemperature" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.wb_temp_k = Some(f);
                    }
                }
                "ColorBalanceTint" | "Tint" | "WhiteBalanceTint" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.wb_tint = Some(f);
                    }
                }
                "Contrast" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.contrast = Some(f);
                    }
                }
                "HighlightRecovery" | "Highlights" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.highlights = Some(f);
                    }
                }
                "ShadowRecovery" | "Shadows" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.shadows = Some(f);
                    }
                }
                "WhiteRecovery" | "Whites" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.whites = Some(f);
                    }
                }
                "BlackRecovery" | "Blacks" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.blacks = Some(f);
                    }
                }
                "Clarity" | "ClarityAmount" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.clarity = Some(f);
                    }
                }
                "Saturation" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.saturation = Some(f);
                    }
                }
                "Rotation" | "CropAngle" => {
                    if let Ok(f) = trimmed.parse::<f64>()
                        && f.is_finite()
                    {
                        out.edit_delta.rotation_deg = Some(f);
                    }
                }
                "CropTop" => crop_vals[0] = trimmed.parse::<f64>().ok().filter(|v| v.is_finite()),
                "CropLeft" => crop_vals[1] = trimmed.parse::<f64>().ok().filter(|v| v.is_finite()),
                "CropBottom" => {
                    crop_vals[2] = trimmed.parse::<f64>().ok().filter(|v| v.is_finite());
                }
                "CropRight" => crop_vals[3] = trimmed.parse::<f64>().ok().filter(|v| v.is_finite()),
                "Crop" => {
                    // Format `"top,left,bottom,right"` or `"top left bottom right"` in normalized 0..=1.
                    let nums: Vec<f64> = trimmed
                        .split([',', ' '])
                        .filter(|s| !s.is_empty())
                        .filter_map(|s| s.parse::<f64>().ok())
                        .filter(|v| v.is_finite())
                        .collect();
                    if nums.len() == 4 {
                        crop_vals = [Some(nums[0]), Some(nums[1]), Some(nums[2]), Some(nums[3])];
                    }
                }
                _ => {}
            }
        }
    }

    if let [Some(top), Some(left), Some(bottom), Some(right)] = crop_vals {
        let rect = CropRect {
            top,
            left,
            bottom,
            right,
            angle_deg: out.edit_delta.rotation_deg.unwrap_or(0.0),
        };
        if rect.validate().is_ok() {
            out.edit_delta.crop = Some(rect);
        }
    }
    out.edit_delta.validate()?;
    Ok(out)
}

fn render_cos_xml(
    asset: &Asset,
    variant: &Variant,
    policy: ParametricEditPolicy,
    report: &mut ConversionReport,
) -> String {
    if let Some(raw_cos) = variant.foreign_passthrough.get("cos")
        && !raw_cos.trim().is_empty()
    {
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "cos:xml".to_owned(),
            asset_id: Some(asset.id),
            path: None,
            message: "preserved existing .cos XML (layers/masks/styles) verbatim".to_owned(),
        });
        return raw_cos.clone();
    }

    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<IMG>\n <DL>\n  <SL Engine=\"1500\">\n",
    );
    let mut emit_e = |k: &str, v: &str| {
        out.push_str("   <E K=\"");
        out.push_str(&escape_xml_attr(k));
        out.push_str("\" V=\"");
        out.push_str(&escape_xml_attr(v));
        out.push_str("\" />\n");
    };

    if asset.metadata.rating.as_i8() > 0 {
        emit_e("Rating", &asset.metadata.rating.as_i8().to_string());
    }
    if let Some(ref lbl) = asset.metadata.color_label
        && let Some(code) = capture_one_code_from_color(lbl)
    {
        emit_e("ColorTag", &code.to_string());
    }

    let ed = &variant.edit_delta;
    let mut mapped_edits = false;
    if policy == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough {
        if let Some(v) = ed.ev_delta {
            emit_e("Exposure", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.wb_temp_k {
            emit_e("ColorBalanceKelvin", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.wb_tint {
            emit_e("ColorBalanceTint", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.contrast {
            emit_e("Contrast", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.highlights {
            emit_e("HighlightRecovery", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.shadows {
            emit_e("ShadowRecovery", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.whites {
            emit_e("WhiteRecovery", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.blacks {
            emit_e("BlackRecovery", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.clarity {
            emit_e("Clarity", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.saturation {
            emit_e("Saturation", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(v) = ed.rotation_deg {
            emit_e("Rotation", &format!("{v}"));
            mapped_edits = true;
        }
        if let Some(c) = &ed.crop {
            emit_e("CropTop", &format!("{}", c.top));
            emit_e("CropLeft", &format!("{}", c.left));
            emit_e("CropBottom", &format!("{}", c.bottom));
            emit_e("CropRight", &format!("{}", c.right));
            mapped_edits = true;
        }
    }
    if mapped_edits {
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Approximate,
            field: "cos:adjustments".to_owned(),
            asset_id: Some(asset.id),
            path: None,
            message: "exported EditDelta to approximate Capture One .cos parameters".to_owned(),
        });
    }

    out.push_str("  </SL>\n </DL>\n</IMG>\n");
    out
}

struct EipInspection {
    asset_id: AssetId,
    raw_len: u64,
    format: Option<String>,
    cos: Option<ParsedCos>,
    xmp: Option<XmpSidecar>,
}

/// Inspects a Capture One `.eip` ZIP archive via `libimg-io`, hashing inner RAW bytes with `blake3`.
fn inspect_eip_and_hash<S: ByteSource + ?Sized>(
    source: &S,
    index: &ZipArchiveIndex,
    rel_hint: &RelPath,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<EipInspection> {
    let raw_entry =
        index
            .find_eip_role(EipEntryRole::RawImage)
            .ok_or_else(|| CatalogError::InvalidField {
                field: "eip".to_owned(),
                detail: format!(
                    "Capture One .eip '{}' contains no RAW/TIFF original payload",
                    rel_hint
                ),
            })?;

    let (asset_id, raw_len) = hash_zip_entry_blake3(source, raw_entry)?;
    let (_, ext) = Path::new(&raw_entry.name)
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.rsplit_once('.'))
        .unwrap_or(("", "IIQ"));
    let format = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());

    let mut parsed_cos = None;
    if let Some(cos_entry) = index.find_eip_role(EipEntryRole::Settings) {
        let bytes = read_zip_entry_bounded(source, cos_entry, MAX_EIP_XML_BYTES)?;
        let xml = String::from_utf8(bytes)
            .map_err(|e| CatalogError::InvalidXml(format!("invalid UTF-8 in .eip .cos: {e}")))?;
        parsed_cos = Some(parse_cos_xml(&xml)?);
    }

    let mut parsed_xmp = None;
    if let Some(xmp_entry) = index.find_eip_role(EipEntryRole::SidecarXmp) {
        let bytes = read_zip_entry_bounded(source, xmp_entry, DEFAULT_MAX_XMP_BYTES)?;
        let xml = String::from_utf8(bytes)
            .map_err(|e| CatalogError::InvalidXmp(format!("invalid UTF-8 in .eip .xmp: {e}")))?;
        parsed_xmp = Some(XmpSidecar::parse(&xml)?);
    }

    for entry in &index.entries {
        match entry.eip_role() {
            EipEntryRole::Mask | EipEntryRole::ColorProfile | EipEntryRole::LensCast => {
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: format!("eip:{}", entry.name),
                    asset_id: Some(asset_id),
                    path: Some(rel_hint.to_string()),
                    message: format!(
                        "preserved/noted Capture One {:?} package member inside .eip",
                        entry.eip_role()
                    ),
                });
            }
            _ => {}
        }
    }

    let _ = opts;
    Ok(EipInspection {
        asset_id,
        raw_len,
        format,
        cos: parsed_cos,
        xmp: parsed_xmp,
    })
}

fn hash_zip_entry_blake3<S: ByteSource + ?Sized>(
    source: &S,
    entry: &ZipEntrySpan,
) -> Result<(AssetId, u64)> {
    match entry.compression {
        ZipCompression::Stored => {
            let mut hasher = blake3::Hasher::new();
            let start = entry.data_range.offset;
            let len = entry.data_range.len;
            let mut offset = 0u64;
            let mut buf = vec![0u8; 64 * 1024];
            while offset < len {
                let take = ((len - offset).min(buf.len() as u64)) as usize;
                source
                    .read_exact_at(start + offset, &mut buf[..take])
                    .map_err(|e| {
                        CatalogError::Io(format!("read .eip entry '{}': {e}", entry.name))
                    })?;
                hasher.update(&buf[..take]);
                offset += take as u64;
            }
            Ok((AssetId(hasher.finalize()), len))
        }
        ZipCompression::Deflate => {
            let bytes = read_zip_entry_bounded(source, entry, MAX_EIP_DEFLATE_RAW_BYTES)?;
            let len = bytes.len() as u64;
            let id = AssetId(blake3::hash(&bytes));
            Ok((id, len))
        }
        ZipCompression::Other(code) => Err(CatalogError::InvalidField {
            field: "eip.compression".to_owned(),
            detail: format!(
                "unsupported compression method {code} for .eip entry '{}'",
                entry.name
            ),
        }),
    }
}

fn read_zip_entry_bounded<S: ByteSource + ?Sized>(
    source: &S,
    entry: &ZipEntrySpan,
    max_uncompressed: usize,
) -> Result<Vec<u8>> {
    let expected =
        usize::try_from(entry.uncompressed_size).map_err(|_| CatalogError::PayloadTooLarge {
            kind: format!("eip:{}", entry.name),
            bytes: usize::MAX,
            max_bytes: max_uncompressed,
        })?;
    if expected > max_uncompressed {
        return Err(CatalogError::PayloadTooLarge {
            kind: format!("eip:{}", entry.name),
            bytes: expected,
            max_bytes: max_uncompressed,
        });
    }
    let comp_len =
        usize::try_from(entry.compressed_size).map_err(|_| CatalogError::PayloadTooLarge {
            kind: format!("eip:{}", entry.name),
            bytes: usize::MAX,
            max_bytes: max_uncompressed,
        })?;
    if comp_len > max_uncompressed {
        return Err(CatalogError::PayloadTooLarge {
            kind: format!("eip:{}", entry.name),
            bytes: comp_len,
            max_bytes: max_uncompressed,
        });
    }
    let mut comp = vec![0u8; comp_len];
    source
        .read_exact_at(entry.data_range.offset, &mut comp)
        .map_err(|e| CatalogError::Io(format!("read .eip entry '{}': {e}", entry.name)))?;
    match entry.compression {
        ZipCompression::Stored => {
            if comp.len() != expected || crc32(&comp) != entry.crc32 {
                return Err(CatalogError::InvalidField {
                    field: "eip.crc32".to_owned(),
                    detail: format!(
                        "stored entry '{}' size/CRC-32 mismatch (actual={}, expected={})",
                        entry.name,
                        comp.len(),
                        expected
                    ),
                });
            }
            Ok(comp)
        }
        ZipCompression::Deflate => {
            let out = decompress_deflate_bounded(&comp, expected)
                .map_err(|e| CatalogError::Io(format!("deflate .eip '{}': {e}", entry.name)))?;
            if out.len() != expected {
                return Err(CatalogError::InvalidField {
                    field: "eip.uncompressed_size".to_owned(),
                    detail: format!(
                        "deflated .eip entry '{}' length {} != declared {}",
                        entry.name,
                        out.len(),
                        expected
                    ),
                });
            }
            if crc32(&out) != entry.crc32 {
                return Err(CatalogError::InvalidField {
                    field: "eip.crc32".to_owned(),
                    detail: format!("CRC-32 mismatch for .eip entry '{}'", entry.name),
                });
            }
            Ok(out)
        }
        ZipCompression::Other(code) => Err(CatalogError::InvalidField {
            field: "eip.compression".to_owned(),
            detail: format!("unsupported compression method {code} in '{}'", entry.name),
        }),
    }
}

fn apply_cos_onto_variant(variant: &mut Variant, cos: &ParsedCos, policy: ParametricEditPolicy) {
    if policy == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough {
        let src = &cos.edit_delta;
        let dst = &mut variant.edit_delta;
        if src.ev_delta.is_some() {
            dst.ev_delta = src.ev_delta;
        }
        if src.wb_temp_k.is_some() {
            dst.wb_temp_k = src.wb_temp_k;
        }
        if src.wb_tint.is_some() {
            dst.wb_tint = src.wb_tint;
        }
        if src.contrast.is_some() {
            dst.contrast = src.contrast;
        }
        if src.highlights.is_some() {
            dst.highlights = src.highlights;
        }
        if src.shadows.is_some() {
            dst.shadows = src.shadows;
        }
        if src.whites.is_some() {
            dst.whites = src.whites;
        }
        if src.blacks.is_some() {
            dst.blacks = src.blacks;
        }
        if src.clarity.is_some() {
            dst.clarity = src.clarity;
        }
        if src.vibrance.is_some() {
            dst.vibrance = src.vibrance;
        }
        if src.saturation.is_some() {
            dst.saturation = src.saturation;
        }
        if src.crop.is_some() {
            dst.crop = src.crop;
        }
        if src.rotation_deg.is_some() {
            dst.rotation_deg = src.rotation_deg;
        }
        if !src.tone_curve.is_empty() {
            dst.tone_curve = src.tone_curve.clone();
        }
    }
    variant
        .foreign_passthrough
        .insert("cos".to_owned(), cos.raw_xml.clone());
}

fn existing_or_master_variant(state: &CatalogState, asset_id: AssetId) -> Variant {
    state
        .get_asset(asset_id)
        .and_then(|a| a.variants.get(&VariantId::master()).cloned())
        .unwrap_or_else(Variant::master)
}

fn import_eip_file(
    path: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let source = FileSource::open(path)
        .map_err(|e| CatalogError::Io(format!("open .eip '{}': {e}", path.display())))?;
    let budget = ResourceBudget::default();
    let index = inspect_zip_source_with_options(&source, ZipInspectOptions::default(), &budget)
        .map_err(|e| CatalogError::InvalidField {
            field: "eip".to_owned(),
            detail: format!("invalid or unsafe .eip archive '{}': {e}", path.display()),
        })?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let ep = dir_endpoint_uri(parent)?;
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image.eip".to_owned());
    let rel = RelPath::parse(&fname)?;

    let EipInspection {
        asset_id,
        raw_len,
        format,
        cos: cos_opt,
        xmp: xmp_opt,
    } = inspect_eip_and_hash(&source, &index, &rel, opts, report)?;

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    let disk_sidecar =
        load_c1_sidecars_from_disk(parent, &rel, Some(asset_id), &opts.policy, report)?;

    let mut sidecar = xmp_opt.or(disk_sidecar).unwrap_or_default();
    apply_cos_and_c1_policy(
        C1PolicyContext {
            rel_path: &rel,
            asset_id,
            cos_opt: cos_opt.as_ref(),
            db_rating: None,
            db_color_code: None,
        },
        &mut sidecar,
        opts,
        report,
    )?;

    let loc = LocationBinding {
        endpoint_uri: ep,
        rel_path: rel.clone(),
        role: crate::model::LocationRole::Original,
        present: true,
        byte_len: Some(raw_len),
        mtime_ns: None,
        sidecar_path: None,
        sidecar_blake3: None,
    };

    apply_sidecar_to_state(
        &mut state,
        &mut clock,
        now_ms,
        ImportedAssetInfo {
            asset_id,
            byte_len: Some(raw_len),
            format,
            pair_key: None,
            location: Some(loc),
        },
        &sidecar,
    )?;
    if let Some(cos) = cos_opt {
        let mut variant = existing_or_master_variant(&state, asset_id);
        apply_cos_onto_variant(&mut variant, &cos, opts.policy.parametric_edits);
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

    report.assets_processed = 1;
    report.assets_created = 1;
    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn import_eip_bytes(
    name: &str,
    data: &[u8],
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let budget = ResourceBudget::default();
    let index = inspect_zip_bytes(data, &budget).map_err(|e| CatalogError::InvalidField {
        field: "eip".to_owned(),
        detail: format!("invalid or unsafe .eip archive '{name}': {e}"),
    })?;
    let source = SliceSource::new(data);
    let rel = sanitize_rel_path(name)?;
    let EipInspection {
        asset_id,
        raw_len,
        format,
        cos: cos_opt,
        xmp: xmp_opt,
    } = inspect_eip_and_hash(&source, &index, &rel, opts, report)?;

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    let mut sidecar = xmp_opt.unwrap_or_default();
    apply_cos_and_c1_policy(
        C1PolicyContext {
            rel_path: &rel,
            asset_id,
            cos_opt: cos_opt.as_ref(),
            db_rating: None,
            db_color_code: None,
        },
        &mut sidecar,
        opts,
        report,
    )?;

    apply_sidecar_to_state(
        &mut state,
        &mut clock,
        now_ms,
        ImportedAssetInfo {
            asset_id,
            byte_len: Some(raw_len),
            format,
            pair_key: None,
            location: None,
        },
        &sidecar,
    )?;
    if let Some(cos) = cos_opt {
        let mut variant = existing_or_master_variant(&state, asset_id);
        apply_cos_onto_variant(&mut variant, &cos, opts.policy.parametric_edits);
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

    report.assets_processed = 1;
    report.assets_created = 1;
    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn import_single_cos_xml(
    name: &str,
    xml: &str,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let cos = parse_cos_xml(xml)?;
    let rel = sanitize_rel_path(name)?;
    let asset_id = offline_surrogate_id("cos", rel.as_str());
    report.push_diagnostic(FieldDiagnostic {
        tier: FidelityTier::Passthrough,
        field: "mudroom:Blake3".to_owned(),
        asset_id: Some(asset_id),
        path: Some(rel.to_string()),
        message: "standalone .cos without media file; assigned offline surrogate ID".to_owned(),
    });

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    let mut sidecar = XmpSidecar::default();
    apply_cos_and_c1_policy(
        C1PolicyContext {
            rel_path: &rel,
            asset_id,
            cos_opt: Some(&cos),
            db_rating: None,
            db_color_code: None,
        },
        &mut sidecar,
        opts,
        report,
    )?;

    apply_sidecar_to_state(
        &mut state,
        &mut clock,
        now_ms,
        ImportedAssetInfo {
            asset_id,
            byte_len: None,
            format: None,
            pair_key: None,
            location: None,
        },
        &sidecar,
    )?;
    mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
    let mut variant = existing_or_master_variant(&state, asset_id);
    apply_cos_onto_variant(&mut variant, &cos, opts.policy.parametric_edits);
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

    report.assets_processed = 1;
    report.assets_created = 1;
    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn import_c1_session_or_dir(
    root: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);
    let ep = dir_endpoint_uri(root)?;

    let mut media_paths = Vec::new();
    let mut xmp_paths = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        if p.strip_prefix(root)
            .ok()
            .is_some_and(|r| r.components().any(|c| c.as_os_str() == "CaptureOne"))
        {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if ext == "xmp" {
            xmp_paths.push(p.to_path_buf());
            continue;
        }
        if matches!(
            ext.as_str(),
            "cos" | "comask" | "lcc" | "icc" | "icm" | "cocatalogdb" | "cosessiondb"
        ) {
            continue;
        }
        media_paths.push(p.to_path_buf());
    }
    media_paths.sort();
    xmp_paths.sort();

    // Sidecar-only Capture One export trees (written by `CaptureOneAdapter::export` with XMPs + `CaptureOne/Settings*/*.cos`):
    if media_paths.is_empty() && !xmp_paths.is_empty() {
        for xp in xmp_paths {
            let rel_os = xp
                .strip_prefix(root)
                .map_err(|e| CatalogError::Io(e.to_string()))?;
            let xmp_rel = sanitize_rel_path(&rel_os.to_string_lossy())?;
            let xml = read_limited_string(&xp, "XMP", DEFAULT_MAX_XMP_BYTES)?;
            let mut sidecar = XmpSidecar::parse(&xml)?;
            let probe = probe_xmp_paired_media(&xp, &xmp_rel, &sidecar)?;
            let media_rel = probe.media_rel;
            let fmt = probe.format;
            let (asset_id, is_surrogate) = match sidecar.asset_id {
                Some(id) => (id, false),
                None => (offline_surrogate_id("c1", media_rel.as_str()), true),
            };
            let pseudo_media = root.join(media_rel.as_str());
            let cos_opt = find_cos_for_media(root, &pseudo_media)?;
            apply_cos_and_c1_policy(
                C1PolicyContext {
                    rel_path: &media_rel,
                    asset_id,
                    cos_opt: cos_opt.as_ref(),
                    db_rating: None,
                    db_color_code: None,
                },
                &mut sidecar,
                opts,
                report,
            )?;
            let loc = LocationBinding {
                endpoint_uri: ep.clone(),
                rel_path: media_rel,
                role: crate::model::LocationRole::Original,
                present: false,
                byte_len: None,
                mtime_ns: None,
                sidecar_path: Some(xmp_rel),
                sidecar_blake3: Some(AssetId(blake3::hash(xml.as_bytes()))),
            };
            let is_new = !state.assets.contains_key(&AssetKey(asset_id));
            apply_sidecar_to_state(
                &mut state,
                &mut clock,
                now_ms,
                ImportedAssetInfo {
                    asset_id,
                    byte_len: None,
                    format: fmt,
                    pair_key: None,
                    location: Some(loc),
                },
                &sidecar,
            )?;
            if is_surrogate {
                mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
            }
            if let Some(cos) = cos_opt {
                let mut variant = existing_or_master_variant(&state, asset_id);
                apply_cos_onto_variant(&mut variant, &cos, opts.policy.parametric_edits);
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
        return Ok(ImportOutput {
            state,
            report: report.clone(),
        });
    }

    for p in media_paths {
        let rel_os = p
            .strip_prefix(root)
            .map_err(|e| CatalogError::Io(e.to_string()))?;
        let rel = sanitize_rel_path(&rel_os.to_string_lossy())?;
        let is_eip = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("eip"));

        let (asset_id, byte_len, format, eip_cos, eip_xmp) = if is_eip {
            let source = FileSource::open(&p)
                .map_err(|e| CatalogError::Io(format!("open .eip '{}': {e}", p.display())))?;
            let index = inspect_zip_source_with_options(
                &source,
                ZipInspectOptions::default(),
                &ResourceBudget::default(),
            )
            .map_err(|e| CatalogError::InvalidField {
                field: "eip".to_owned(),
                detail: format!("invalid or unsafe .eip '{}': {e}", p.display()),
            })?;
            let EipInspection {
                asset_id,
                raw_len,
                format,
                cos,
                xmp,
            } = inspect_eip_and_hash(&source, &index, &rel, opts, report)?;
            (asset_id, raw_len, format, cos, xmp)
        } else {
            let (id, len) = hash_file_blake3(&p)?;
            let (_, ext) = rel.stem_and_ext();
            let fmt = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
            (id, len, fmt, None, None)
        };

        let disk_cos = find_cos_for_media(root, &p)?;
        let cos_opt = eip_cos.or(disk_cos);
        let disk_xmp = load_c1_sidecars_from_disk(
            p.parent().unwrap_or(root),
            &rel,
            Some(asset_id),
            &opts.policy,
            report,
        )?;
        let mut sidecar = disk_xmp.or(eip_xmp).unwrap_or_default();
        apply_cos_and_c1_policy(
            C1PolicyContext {
                rel_path: &rel,
                asset_id,
                cos_opt: cos_opt.as_ref(),
                db_rating: None,
                db_color_code: None,
            },
            &mut sidecar,
            opts,
            report,
        )?;

        let loc = LocationBinding {
            endpoint_uri: ep.clone(),
            rel_path: rel.clone(),
            role: crate::model::LocationRole::Original,
            present: true,
            byte_len: Some(byte_len),
            mtime_ns: None,
            sidecar_path: None,
            sidecar_blake3: None,
        };

        let is_new = !state.assets.contains_key(&AssetKey(asset_id));
        apply_sidecar_to_state(
            &mut state,
            &mut clock,
            now_ms,
            ImportedAssetInfo {
                asset_id,
                byte_len: Some(byte_len),
                format,
                pair_key: None,
                location: Some(loc),
            },
            &sidecar,
        )?;
        if let Some(cos) = cos_opt {
            let mut variant = existing_or_master_variant(&state, asset_id);
            apply_cos_onto_variant(&mut variant, &cos, opts.policy.parametric_edits);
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

    Ok(ImportOutput {
        state,
        report: report.clone(),
    })
}

fn find_cos_for_media(session_root: &Path, media_path: &Path) -> Result<Option<ParsedCos>> {
    let Some(parent) = media_path.parent() else {
        return Ok(None);
    };
    let file_name = media_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem_name = media_path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut candidate_dirs = Vec::new();
    for base in [parent, session_root] {
        let c1 = base.join("CaptureOne");
        if c1.is_dir()
            && let Ok(entries) = std::fs::read_dir(&c1)
        {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("Settings"))
                })
                .collect();
            dirs.sort_by_key(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let ver = name
                    .strip_prefix("Settings")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                (std::cmp::Reverse(ver), std::cmp::Reverse(name.to_owned()))
            });
            candidate_dirs.extend(dirs);
        }
    }

    let has_ext = media_path.extension().is_some();
    for dir in candidate_dirs {
        for cand in [
            dir.join(format!("{file_name}.cos")),
            dir.join(format!("{stem_name}.cos")),
        ] {
            if cand.is_file() {
                let xml = read_limited_string(&cand, "COS", MAX_EIP_XML_BYTES)?;
                return Ok(Some(parse_cos_xml(&xml)?));
            }
        }
        if !has_ext
            && !stem_name.is_empty()
            && let Ok(rd) = std::fs::read_dir(&dir)
        {
            let prefix = format!("{stem_name}.");
            let mut stem_matches: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".cos"))
                })
                .collect();
            stem_matches.sort();
            if stem_matches.len() == 1 {
                let xml = read_limited_string(&stem_matches[0], "COS", MAX_EIP_XML_BYTES)?;
                return Ok(Some(parse_cos_xml(&xml)?));
            }
        }
    }
    Ok(None)
}

fn load_c1_sidecars_from_disk(
    parent_dir: &Path,
    rel_path: &RelPath,
    asset_id: Option<AssetId>,
    policy: &crate::adapter::ConversionPolicy,
    report: &mut ConversionReport,
) -> Result<Option<XmpSidecar>> {
    load_best_sidecar_for_asset(parent_dir, rel_path, asset_id, policy, report)
        .map(|opt| opt.map(|(_, s)| s))
}

struct C1PolicyContext<'a> {
    rel_path: &'a RelPath,
    asset_id: AssetId,
    cos_opt: Option<&'a ParsedCos>,
    db_rating: Option<i8>,
    db_color_code: Option<i64>,
}

fn apply_cos_and_c1_policy(
    ctx: C1PolicyContext<'_>,
    sidecar: &mut XmpSidecar,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let C1PolicyContext {
        rel_path,
        asset_id,
        cos_opt,
        db_rating,
        db_color_code,
    } = ctx;
    let rating_val = db_rating.or_else(|| cos_opt.and_then(|c| c.rating.map(|r| r.as_i8())));
    if let Some(r) = rating_val
        && (-1..=5).contains(&r)
        && sidecar.metadata.rating == Rating::UNRATED
    {
        sidecar.metadata.rating = Rating::new(r)?;
    }

    let color_code = db_color_code.or_else(|| cos_opt.and_then(|c| c.color_code));
    if let Some(code) = color_code
        && let Some(lbl) = capture_one_color_from_code(code)
    {
        sidecar.metadata.color_label = normalize_color_label_for_policy(
            lbl.as_str(),
            opts.policy.color_labels,
            false,
            report,
            Some(asset_id),
            "c1:ColorTag",
        )?;
    }

    let (inferred_flag, reason) = infer_c1_flag(
        sidecar.metadata.flag,
        rel_path,
        color_code,
        opts.policy.capture_one_pick,
    );
    if let Some(why) = reason {
        sidecar.metadata.flag = inferred_flag;
        report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Approximate,
            field: "mudroom:Flag".to_owned(),
            asset_id: Some(asset_id),
            path: Some(rel_path.to_string()),
            message: why.to_owned(),
        });
    }

    if let Some(cos) = cos_opt {
        if !cos.edit_delta.is_empty()
            && opts.policy.parametric_edits
                == ParametricEditPolicy::MapCoreApproximateAndPreservePassthrough
        {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "cos:adjustments".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "mapped Capture One .cos EV/WB/tone/crop to approximate EditDelta"
                    .to_owned(),
            });
        }
        if cos.has_layers_or_masks || !cos.raw_xml.is_empty() {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Passthrough,
                field: "cos:passthrough".to_owned(),
                asset_id: Some(asset_id),
                path: Some(rel_path.to_string()),
                message: "preserved .cos XML (layers/masks/styles) verbatim as Passthrough"
                    .to_owned(),
            });
        }
    }

    Ok(())
}

// --- Capture One SQLite DB (`.cocatalogdb` / `.cosessiondb`) Import & Export ---

#[derive(Debug, Clone)]
struct C1PathLoc {
    pk: i64,
    rel_path: String,
    root_path: Option<String>,
}

#[derive(Debug, Clone)]
struct C1ImageRow {
    pk: i64,
    filename: String,
    loc_pk: Option<i64>,
    uid: String,
    capture_time: Option<String>,
    camera_make: Option<String>,
    camera_model: Option<String>,
    lens: Option<String>,
}

#[derive(Debug, Clone)]
struct C1VariantRow {
    pk: i64,
    image_pk: i64,
    variant_index: i64,
    rating: Option<i8>,
    color_code: Option<i64>,
    name: Option<String>,
    is_primary: bool,
}

fn import_c1_db_conn(
    conn: &Connection,
    db_path: &Path,
    opts: &ImportOptions,
    report: &mut ConversionReport,
) -> Result<ImportOutput> {
    if !sqlite_table_exists(conn, "ZIMAGE") {
        return Err(CatalogError::InvalidField {
            field: "capture_one_db".to_owned(),
            detail: format!(
                "'{}' is missing required Capture One ZIMAGE table",
                db_path.display()
            ),
        });
    }

    let db_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let default_ep = dir_endpoint_uri(db_dir)?;

    let path_locs = load_c1_path_locs(conn)?;
    let images = load_c1_images(conn)?;
    let variants = load_c1_variants(conn)?;
    let keywords = load_c1_keywords(conn)?;
    let img_keywords = load_c1_image_keywords(conn)?;
    let stacks = load_c1_stacks(conn)?;

    let mut variants_by_image: BTreeMap<i64, Vec<C1VariantRow>> = BTreeMap::new();
    for v in &variants {
        variants_by_image
            .entry(v.image_pk)
            .or_default()
            .push(v.clone());
    }

    let mut state = CatalogState::new(opts.catalog_id.clone())?;
    let now_ms = now_unix_ms();
    let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

    let mut variant_pk_to_ref: BTreeMap<i64, VariantRef> = BTreeMap::new();
    let mut image_pk_to_master_ref: BTreeMap<i64, VariantRef> = BTreeMap::new();
    let mut folder_collections: BTreeMap<String, CollectionId> = BTreeMap::new();

    for img in &images {
        let loc = img.loc_pk.and_then(|pk| path_locs.get(&pk));
        let folder_rel = loc.map_or("", |l| l.rel_path.as_str()).trim_matches('/');
        let combined = if folder_rel.is_empty() {
            img.filename.clone()
        } else {
            format!("{folder_rel}/{}", img.filename)
        };
        let rel_path = sanitize_rel_path(&combined)?;

        let root_disk = loc
            .and_then(|l| l.root_path.as_deref())
            .filter(|r| !r.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| db_dir.to_path_buf());

        let disk_path = root_disk.join(rel_path.as_str());
        let endpoint_uri = dir_endpoint_uri(&root_disk).unwrap_or_else(|_| default_ep.clone());

        let is_eip = disk_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("eip"));

        let (present, byte_len, physical_id, eip_cos, eip_xmp, eip_fmt) = if disk_path.is_file() {
            if is_eip {
                let source = FileSource::open(&disk_path).map_err(|e| {
                    CatalogError::Io(format!("open .eip '{}': {e}", disk_path.display()))
                })?;
                let index = inspect_zip_source_with_options(
                    &source,
                    ZipInspectOptions::default(),
                    &ResourceBudget::default(),
                )
                .map_err(|e| CatalogError::InvalidField {
                    field: "eip".to_owned(),
                    detail: format!("invalid or unsafe .eip '{}': {e}", disk_path.display()),
                })?;
                let EipInspection {
                    asset_id: id,
                    raw_len: len,
                    format: fmt,
                    cos,
                    xmp,
                } = inspect_eip_and_hash(&source, &index, &rel_path, opts, report)?;
                (true, Some(len), Some(id), cos, xmp, fmt)
            } else {
                let (id, len) = hash_file_blake3(&disk_path)?;
                (true, Some(len), Some(id), None, None, None)
            }
        } else {
            (false, None, None, None, None, None)
        };

        let disk_xmp = load_c1_sidecars_from_disk(
            disk_path.parent().unwrap_or(db_dir),
            &rel_path,
            physical_id,
            &opts.policy,
            report,
        )?;
        let disk_cos = if disk_path.is_file() {
            match find_cos_for_media(db_dir, &disk_path)? {
                Some(cos) => Some(cos),
                None => find_cos_for_media(db_dir, &db_dir.join(rel_path.as_str()))?,
            }
        } else {
            find_cos_for_media(db_dir, &db_dir.join(rel_path.as_str()))?
        };
        let cos_opt = eip_cos.or(disk_cos);
        let mut sidecar = disk_xmp.or(eip_xmp).unwrap_or_default();

        let uid_asset_id = AssetId::from_hex(img.uid.trim()).ok();
        let (asset_id, is_surrogate) = match (physical_id, sidecar.asset_id, uid_asset_id) {
            (Some(id), _, _) => (id, false),
            (None, Some(id), _) => (id, false),
            (None, None, Some(id)) => (id, false),
            (None, None, None) => {
                let key = if !img.uid.is_empty() {
                    format!("{}:{rel_path}", img.uid)
                } else {
                    rel_path.to_string()
                };
                let id = offline_surrogate_id("c1", &key);
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "mudroom:Blake3".to_owned(),
                    asset_id: Some(id),
                    path: Some(rel_path.to_string()),
                    message:
                        "Capture One media offline; assigned deterministic offline surrogate ID"
                            .to_owned(),
                });
                (id, true)
            }
        };

        let img_vars = variants_by_image.get(&img.pk);
        let primary_var = img_vars.and_then(|list| {
            list.iter()
                .find(|v| v.is_primary)
                .or_else(|| list.iter().min_by_key(|v| (v.variant_index, v.pk)))
        });
        let primary_pk = primary_var.map(|v| v.pk);

        if sidecar.metadata.capture_time.is_none() {
            sidecar.metadata.capture_time = img.capture_time.clone();
        }
        if sidecar.metadata.camera_make.is_none() {
            sidecar.metadata.camera_make = img.camera_make.clone();
        }
        if sidecar.metadata.camera_model.is_none() {
            sidecar.metadata.camera_model = img.camera_model.clone();
        }
        if sidecar.metadata.lens.is_none() {
            sidecar.metadata.lens = img.lens.clone();
        }

        if let Some(kids) = img_keywords.get(&img.pk) {
            for kid in kids {
                if let Some(tp) = resolve_c1_keyword_path(*kid, &keywords)? {
                    sidecar.metadata.tags.insert(tp);
                }
            }
        }

        apply_cos_and_c1_policy(
            C1PolicyContext {
                rel_path: &rel_path,
                asset_id,
                cos_opt: cos_opt.as_ref(),
                db_rating: primary_var.and_then(|v| v.rating),
                db_color_code: primary_var.and_then(|v| v.color_code),
            },
            &mut sidecar,
            opts,
            report,
        )?;

        let (_, ext) = rel_path.stem_and_ext();
        let format = eip_fmt.or_else(|| (!ext.is_empty()).then(|| ext.to_ascii_uppercase()));
        let pair_key = stacks.get(&img.pk).map(|sid| {
            let (stem, _) = rel_path.stem_and_ext();
            PairKey {
                kind: PairKind::Bracket,
                stem: stem.to_owned(),
                capture_time: img.capture_time.clone(),
                camera_serial: None,
                group_id: Some(format!("c1-stack-{sid}")),
            }
        });

        let binding = LocationBinding {
            endpoint_uri,
            rel_path: rel_path.clone(),
            role: crate::model::LocationRole::Original,
            present,
            byte_len,
            mtime_ns: None,
            sidecar_path: None,
            sidecar_blake3: None,
        };

        let is_new = !state.assets.contains_key(&AssetKey(asset_id));
        apply_sidecar_to_state(
            &mut state,
            &mut clock,
            now_ms,
            ImportedAssetInfo {
                asset_id,
                byte_len,
                format,
                pair_key,
                location: Some(binding),
            },
            &sidecar,
        )?;
        if is_surrogate {
            mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
        }

        // Record variants (master + virtual copies).
        let mut master_ref = VariantRef {
            asset_id,
            variant_id: VariantId::master(),
        };
        if let Some(vars) = img_vars {
            for v in vars {
                let is_master = primary_pk == Some(v.pk);
                let vid = if is_master {
                    VariantId::master()
                } else {
                    VariantId::parse(&format!("c1-v-{}", v.pk))?
                };
                let vref = VariantRef {
                    asset_id,
                    variant_id: vid.clone(),
                };
                variant_pk_to_ref.insert(v.pk, vref.clone());
                if is_master {
                    master_ref = vref;
                }
                let mut variant = if is_master {
                    let mut m = existing_or_master_variant(&state, asset_id);
                    if v.name.is_some() {
                        m.name = v.name.clone();
                    }
                    m
                } else {
                    Variant {
                        id: vid,
                        name: v.name.clone(),
                        is_master: false,
                        look_profile_id: None,
                        edit_delta: EditDelta::default(),
                        foreign_passthrough: BTreeMap::new(),
                    }
                };
                if is_master && let Some(ref cos) = cos_opt {
                    apply_cos_onto_variant(&mut variant, cos, opts.policy.parametric_edits);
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
        } else if let Some(ref cos) = cos_opt {
            let mut variant = existing_or_master_variant(&state, asset_id);
            apply_cos_onto_variant(&mut variant, cos, opts.policy.parametric_edits);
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
        image_pk_to_master_ref.insert(img.pk, master_ref.clone());

        if opts.policy.folders_vs_collections == FolderCollectionPolicy::MirrorFoldersAsCollections
            && !folder_rel.is_empty()
        {
            let col_id = if let Some(cid) = folder_collections.get(folder_rel) {
                cid.clone()
            } else {
                let cid =
                    CollectionId::parse(&format!("c1-folder-{}", folder_collections.len() + 1))?;
                let ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::UpsertCollection {
                        id: cid.clone(),
                        name: folder_rel.to_owned(),
                        parent_id: None,
                        role: CollectionRole::Set,
                        sort_order: folder_collections.len() as i64,
                        smart_query: None,
                    },
                )?;
                state.apply_event(&ev)?;
                folder_collections.insert(folder_rel.to_owned(), cid.clone());
                report.collections_processed += 1;
                cid
            };
            let ev = make_event(
                &mut clock,
                now_ms,
                CatalogOp::AddCollectionItem {
                    collection_id: col_id,
                    item: master_ref,
                    order_key: img.pk as f64,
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

    import_c1_collections(
        conn,
        &variant_pk_to_ref,
        &image_pk_to_master_ref,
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

fn load_c1_path_locs(conn: &Connection) -> Result<BTreeMap<i64, C1PathLoc>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "ZPATHLOCATION") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "ZPATHLOCATION");
    let root_col = if cols.contains("ZMACROOTPATH") {
        "ZMACROOTPATH"
    } else if cols.contains("ZWINROOTPATH") {
        "ZWINROOTPATH"
    } else if cols.contains("ZROOTPATH") {
        "ZROOTPATH"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT Z_PK, {}, {root_col} FROM ZPATHLOCATION",
        if cols.contains("ZRELATIVEPATH") {
            "ZRELATIVEPATH"
        } else {
            "''"
        }
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZPATHLOCATION: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(C1PathLoc {
                pk: row.get(0)?,
                rel_path: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                root_path: row.get(2)?,
            })
        })
        .map_err(|e| CatalogError::Io(format!("read ZPATHLOCATION: {e}")))?;
    for r in rows {
        let loc = r.map_err(|e| CatalogError::Io(format!("row ZPATHLOCATION: {e}")))?;
        map.insert(loc.pk, loc);
    }
    Ok(map)
}

fn load_c1_images(conn: &Connection) -> Result<Vec<C1ImageRow>> {
    let cols = sqlite_table_columns(conn, "ZIMAGE");
    let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
    let sql = format!(
        "SELECT Z_PK, {}, {}, {}, {}, {}, {}, {} FROM ZIMAGE ORDER BY Z_PK ASC",
        if cols.contains("ZIMAGEFILENAME") {
            "ZIMAGEFILENAME"
        } else {
            "''"
        },
        opt("ZIMAGELOCATION"),
        if cols.contains("ZUID") {
            "ZUID"
        } else if cols.contains("ZUUID") {
            "ZUUID"
        } else {
            "''"
        },
        opt("ZCAPTUREDATE"),
        opt("ZCAMERAMAKE"),
        opt("ZCAMERAMODEL"),
        opt("ZLENSMODEL"),
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZIMAGE: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            let capture_time = match row.get_ref(4)? {
                rusqlite::types::ValueRef::Null => None,
                rusqlite::types::ValueRef::Text(b) => String::from_utf8(b.to_vec()).ok(),
                rusqlite::types::ValueRef::Real(f) => coredata_to_iso8601(f),
                rusqlite::types::ValueRef::Integer(i) => coredata_to_iso8601(i as f64),
                rusqlite::types::ValueRef::Blob(_) => None,
            };
            Ok(C1ImageRow {
                pk: row.get(0)?,
                filename: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                loc_pk: row.get(2)?,
                uid: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                capture_time,
                camera_make: row.get(5)?,
                camera_model: row.get(6)?,
                lens: row.get(7)?,
            })
        })
        .map_err(|e| CatalogError::Io(format!("read ZIMAGE: {e}")))?;
    let mut out = Vec::new();
    for r in rows {
        let img = r.map_err(|e| CatalogError::Io(format!("row ZIMAGE: {e}")))?;
        if !img.filename.trim().is_empty() {
            out.push(img);
        }
    }
    Ok(out)
}

fn load_c1_variants(conn: &Connection) -> Result<Vec<C1VariantRow>> {
    let mut out = Vec::new();
    if !sqlite_table_exists(conn, "ZVARIANT") {
        return Ok(out);
    }
    let cols = sqlite_table_columns(conn, "ZVARIANT");
    let opt = |c: &'static str| if cols.contains(c) { c } else { "NULL" };
    let sql = format!(
        "SELECT Z_PK, ZIMAGE, {}, {}, {}, {}, {} FROM ZVARIANT ORDER BY Z_PK ASC",
        if cols.contains("ZVARIANTINDEX") {
            "ZVARIANTINDEX"
        } else {
            "0"
        },
        opt("ZRATING"),
        if cols.contains("ZCOLOR") {
            "ZCOLOR"
        } else {
            opt("ZCOLORTAG")
        },
        opt("ZVARIANTNAME"),
        if cols.contains("ZISPRIMARY") {
            "ZISPRIMARY"
        } else {
            "0"
        },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZVARIANT: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            let rating_i64: Option<i64> = row.get(3)?;
            let is_primary_i64: Option<i64> = row.get(6)?;
            Ok(C1VariantRow {
                pk: row.get(0)?,
                image_pk: row.get(1)?,
                variant_index: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                rating: rating_i64.and_then(|v| i8::try_from(v).ok()),
                color_code: row.get(4)?,
                name: row.get(5)?,
                is_primary: is_primary_i64.unwrap_or(0) != 0,
            })
        })
        .map_err(|e| CatalogError::Io(format!("read ZVARIANT: {e}")))?;
    for r in rows {
        out.push(r.map_err(|e| CatalogError::Io(format!("row ZVARIANT: {e}")))?);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct C1Keyword {
    name: String,
    parent: Option<i64>,
}

fn load_c1_keywords(conn: &Connection) -> Result<BTreeMap<i64, C1Keyword>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "ZKEYWORD") {
        return Ok(map);
    }
    let cols = sqlite_table_columns(conn, "ZKEYWORD");
    let sql = format!(
        "SELECT Z_PK, ZNAME, {} FROM ZKEYWORD",
        if cols.contains("ZPARENT") {
            "ZPARENT"
        } else {
            "NULL"
        }
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZKEYWORD: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
        .map_err(|e| CatalogError::Io(format!("read ZKEYWORD: {e}")))?;
    for r in rows {
        let (pk, name, parent) = r.map_err(|e| CatalogError::Io(format!("row ZKEYWORD: {e}")))?;
        if let Some(n) = name.filter(|s| !s.trim().is_empty()) {
            map.insert(pk, C1Keyword { name: n, parent });
        }
    }
    Ok(map)
}

fn resolve_c1_keyword_path(pk: i64, kws: &BTreeMap<i64, C1Keyword>) -> Result<Option<TagPath>> {
    let mut segs = Vec::new();
    let mut cur = Some(pk);
    let mut seen = BTreeSet::new();
    while let Some(id) = cur {
        if !seen.insert(id) {
            break;
        }
        let Some(k) = kws.get(&id) else {
            break;
        };
        segs.push(k.name.trim());
        cur = k.parent;
    }
    if segs.is_empty() {
        return Ok(None);
    }
    segs.reverse();
    Ok(Some(TagPath::parse(&segs.join("|"))?))
}

fn load_c1_image_keywords(conn: &Connection) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut map: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if !sqlite_table_exists(conn, "ZIMAGEKEYWORD") {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare("SELECT ZIMAGE, ZKEYWORD FROM ZIMAGEKEYWORD")
        .map_err(|e| CatalogError::Io(format!("query ZIMAGEKEYWORD: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| CatalogError::Io(format!("read ZIMAGEKEYWORD: {e}")))?;
    for r in rows {
        let (img, kw) = r.map_err(|e| CatalogError::Io(format!("row ZIMAGEKEYWORD: {e}")))?;
        map.entry(img).or_default().push(kw);
    }
    Ok(map)
}

fn load_c1_stacks(conn: &Connection) -> Result<BTreeMap<i64, i64>> {
    let mut map = BTreeMap::new();
    if !sqlite_table_exists(conn, "ZSTACKIMAGE") {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare("SELECT ZIMAGE, ZSTACK FROM ZSTACKIMAGE")
        .map_err(|e| CatalogError::Io(format!("query ZSTACKIMAGE: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| CatalogError::Io(format!("read ZSTACKIMAGE: {e}")))?;
    for r in rows {
        let (img, stack) = r.map_err(|e| CatalogError::Io(format!("row ZSTACKIMAGE: {e}")))?;
        map.insert(img, stack);
    }
    Ok(map)
}

fn import_c1_collections(
    conn: &Connection,
    variant_pk_to_ref: &BTreeMap<i64, VariantRef>,
    image_pk_to_master_ref: &BTreeMap<i64, VariantRef>,
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    report: &mut ConversionReport,
) -> Result<()> {
    if !sqlite_table_exists(conn, "ZCOLLECTION") {
        return Ok(());
    }
    let cols = sqlite_table_columns(conn, "ZCOLLECTION");
    let sql = format!(
        "SELECT Z_PK, ZNAME, {}, {}, {}, {} FROM ZCOLLECTION ORDER BY Z_PK ASC",
        if cols.contains("ZPARENT") {
            "ZPARENT"
        } else {
            "NULL"
        },
        if cols.contains("ZKIND") {
            "ZKIND"
        } else if cols.contains("ZCOLLECTIONTYPE") {
            "ZCOLLECTIONTYPE"
        } else {
            "'album'"
        },
        if cols.contains("ZSORTORDER") {
            "ZSORTORDER"
        } else {
            "0"
        },
        if cols.contains("ZQUERY") {
            "ZQUERY"
        } else {
            "NULL"
        },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CatalogError::Io(format!("query ZCOLLECTION: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            let kind = match row.get_ref(3)? {
                rusqlite::types::ValueRef::Null => None,
                rusqlite::types::ValueRef::Text(b) => String::from_utf8(b.to_vec()).ok(),
                rusqlite::types::ValueRef::Integer(i) => Some(match i {
                    1 => "project".to_owned(),
                    2 => "smart".to_owned(),
                    3 => "group".to_owned(),
                    4 => "set".to_owned(),
                    _ => "album".to_owned(),
                }),
                rusqlite::types::ValueRef::Real(f) => Some(f.to_string()),
                rusqlite::types::ValueRef::Blob(_) => None,
            };
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                kind,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|e| CatalogError::Io(format!("read ZCOLLECTION: {e}")))?;

    let mut parsed = Vec::new();
    for r in rows {
        let (pk, name, parent, kind, sort, query) =
            r.map_err(|e| CatalogError::Io(format!("row ZCOLLECTION: {e}")))?;
        let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
            continue;
        };
        parsed.push((
            pk,
            name,
            parent,
            kind.unwrap_or_default(),
            sort.unwrap_or(pk),
            query,
        ));
    }

    let valid_pks: BTreeSet<i64> = parsed.iter().map(|(pk, ..)| *pk).collect();
    for (pk, name, parent, kind, sort_order, query) in parsed {
        let cid = CollectionId::parse(&format!("c1-col-{pk}"))?;
        let parent_id = parent
            .filter(|p| valid_pks.contains(p))
            .map(|p| CollectionId::parse(&format!("c1-col-{p}")))
            .transpose()?;

        let role = match kind.to_ascii_lowercase().as_str() {
            "project" => CollectionRole::Project,
            "group" => CollectionRole::Group,
            "smart" | "smart_album" | "smartalbum" => CollectionRole::SmartAlbum,
            "set" => CollectionRole::Set,
            _ => CollectionRole::Album,
        };
        let smart_query = if role == CollectionRole::SmartAlbum {
            match query
                .as_deref()
                .and_then(|q| serde_json::from_str::<SmartPredicate>(q).ok())
                .filter(|p| p.validate().is_ok())
            {
                Some(pred) => Some(pred),
                None => {
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: "ZCOLLECTION.ZQUERY".to_owned(),
                        asset_id: None,
                        path: Some(name.clone()),
                        message: "unrecognized Capture One smart album query; imported with fail-closed empty SmartAlbum predicate (raw query omitted)".to_owned(),
                    });
                    Some(SmartPredicate::Or(vec![]))
                }
            }
        } else {
            None
        };

        let ev = make_event(
            clock,
            now_ms,
            CatalogOp::UpsertCollection {
                id: cid,
                name,
                parent_id,
                role,
                sort_order,
                smart_query,
            },
        )?;
        state.apply_event(&ev)?;
        report.collections_processed += 1;
    }

    if sqlite_table_exists(conn, "ZCOLLECTIONIMAGE") {
        let ccols = sqlite_table_columns(conn, "ZCOLLECTIONIMAGE");
        let has_var = ccols.contains("ZVARIANT");
        let has_img = ccols.contains("ZIMAGE");
        let sql = format!(
            "SELECT ZCOLLECTION, {}, {}, {} FROM ZCOLLECTIONIMAGE",
            if has_var { "ZVARIANT" } else { "NULL" },
            if has_img { "ZIMAGE" } else { "NULL" },
            if ccols.contains("ZSORTORDER") {
                "ZSORTORDER"
            } else {
                "0"
            },
        );
        let mut cstmt = conn
            .prepare(&sql)
            .map_err(|e| CatalogError::Io(format!("query ZCOLLECTIONIMAGE: {e}")))?;
        let crows = cstmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })
            .map_err(|e| CatalogError::Io(format!("read ZCOLLECTIONIMAGE: {e}")))?;
        for (idx, r) in crows.enumerate() {
            let (col_pk, var_pk, img_pk, sort_ord) =
                r.map_err(|e| CatalogError::Io(format!("row ZCOLLECTIONIMAGE: {e}")))?;
            if !valid_pks.contains(&col_pk) {
                continue;
            }
            let vref = var_pk
                .and_then(|vp| variant_pk_to_ref.get(&vp).cloned())
                .or_else(|| img_pk.and_then(|ip| image_pk_to_master_ref.get(&ip).cloned()));
            let Some(item) = vref else {
                continue;
            };
            let order_key = sort_ord.map_or(idx as f64, |s| s as f64);
            let ev = make_event(
                clock,
                now_ms,
                CatalogOp::AddCollectionItem {
                    collection_id: CollectionId::parse(&format!("c1-col-{col_pk}"))?,
                    item,
                    order_key,
                },
            )?;
            state.apply_event(&ev)?;
        }
    }

    Ok(())
}

fn export_c1_xmp_dir(
    catalog: &CatalogState,
    dir: Option<&Path>,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<Vec<(RelPath, String)>> {
    export_assets_to_xmp_dir(
        catalog,
        dir,
        opts,
        false,
        |asset, sidecar, rep| {
            if let Some(master) = asset
                .variants
                .values()
                .find(|v| v.is_master)
                .or_else(|| asset.variants.values().next())
                && master.foreign_passthrough.contains_key("cos")
            {
                rep.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "cos:xml".to_owned(),
                    asset_id: Some(asset.id),
                    path: None,
                    message: "Capture One .cos layers/masks preserved in canonical passthrough"
                        .to_owned(),
                });
            }
            let _ = sidecar;
            Ok(())
        },
        report,
    )
}

fn export_single_cos_file(
    catalog: &CatalogState,
    target_cos: &Path,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let assets = catalog.active_assets();
    report.assets_processed = assets.len();
    if assets.len() > 1 {
        return Err(CatalogError::invalid_field(
            "target",
            format!(
                "single .cos file export supports at most 1 asset, but catalog has {}; export to a directory or .cocatalogdb",
                assets.len()
            ),
        ));
    }
    let Some(asset) = assets.first() else {
        return Err(CatalogError::NotFound(
            "cannot export single .cos file from an empty catalog".to_owned(),
        ));
    };
    let master = asset
        .variants
        .values()
        .find(|v| v.is_master)
        .or_else(|| asset.variants.values().next())
        .cloned()
        .unwrap_or_else(Variant::master);
    let xml = render_cos_xml(asset, &master, opts.policy.parametric_edits, report);
    if !opts.dry_run {
        write_atomic(target_cos, xml.as_bytes())?;
    }
    report.sidecars_written += 1;
    report.assets_updated += 1;
    Ok(())
}

fn export_c1_cos_tree(
    catalog: &CatalogState,
    dir: &Path,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    for asset in catalog.active_assets() {
        let rel = asset_export_rel_path(&asset)?;
        let parent_rel = rel.parent_dir();
        let file_name = rel.file_name();
        let master = asset
            .variants
            .values()
            .find(|v| v.is_master)
            .or_else(|| asset.variants.values().next())
            .cloned()
            .unwrap_or_else(Variant::master);
        let xml = render_cos_xml(&asset, &master, opts.policy.parametric_edits, report);
        if !opts.dry_run {
            let base = if parent_rel.is_empty() {
                dir.to_path_buf()
            } else {
                dir.join(parent_rel)
            };
            let cos_path = base
                .join("CaptureOne")
                .join("Settings150")
                .join(format!("{file_name}.cos"));
            write_atomic(&cos_path, xml.as_bytes())?;
        }
        report.sidecars_written += 1;
    }
    Ok(())
}

fn export_c1_db_copy(
    catalog: &CatalogState,
    target_db: &Path,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    let assets = catalog.active_assets();
    let collections = catalog.active_collections();
    report.assets_processed = assets.len();
    report.collections_processed = collections.len();

    let backup_path = write_sqlite_copy_verified(target_db, opts.dry_run, |conn| {
        conn.execute_batch(
            "CREATE TABLE ZPATHLOCATION (
                 Z_PK INTEGER PRIMARY KEY,
                 ZRELATIVEPATH TEXT NOT NULL,
                 ZMACROOTPATH TEXT
             );
             CREATE TABLE ZIMAGE (
                 Z_PK INTEGER PRIMARY KEY,
                 ZIMAGEFILENAME TEXT NOT NULL,
                 ZIMAGELOCATION INTEGER NOT NULL,
                 ZUID TEXT NOT NULL,
                 ZCAPTUREDATE TEXT,
                 ZCAMERAMAKE TEXT,
                 ZCAMERAMODEL TEXT,
                 ZLENSMODEL TEXT
             );
             CREATE TABLE ZVARIANT (
                 Z_PK INTEGER PRIMARY KEY,
                 ZIMAGE INTEGER NOT NULL,
                 ZVARIANTINDEX INTEGER NOT NULL,
                 ZRATING INTEGER,
                 ZCOLOR INTEGER,
                 ZVARIANTNAME TEXT,
                 ZISPRIMARY INTEGER NOT NULL
             );
             CREATE TABLE ZKEYWORD (
                 Z_PK INTEGER PRIMARY KEY,
                 ZNAME TEXT NOT NULL,
                 ZPARENT INTEGER
             );
             CREATE TABLE ZIMAGEKEYWORD (
                 ZIMAGE INTEGER NOT NULL,
                 ZKEYWORD INTEGER NOT NULL
             );
             CREATE TABLE ZCOLLECTION (
                 Z_PK INTEGER PRIMARY KEY,
                 ZNAME TEXT NOT NULL,
                 ZPARENT INTEGER,
                 ZKIND TEXT NOT NULL,
                 ZSORTORDER INTEGER NOT NULL,
                 ZQUERY TEXT
             );
             CREATE TABLE ZCOLLECTIONIMAGE (
                 ZCOLLECTION INTEGER NOT NULL,
                 ZVARIANT INTEGER NOT NULL,
                 ZIMAGE INTEGER NOT NULL,
                 ZSORTORDER INTEGER NOT NULL
             );",
        )
        .map_err(|e| CatalogError::Io(format!("create Capture One schema: {e}")))?;

        let mut loc_map: BTreeMap<(String, String), i64> = BTreeMap::new();
        let mut next_loc_pk = 1i64;
        let mut next_var_pk = 1i64;
        let mut next_kw_pk = 1i64;
        let mut kw_map: BTreeMap<(Option<i64>, String), i64> = BTreeMap::new();
        let mut vref_to_pks: BTreeMap<VariantRef, (i64, i64)> = BTreeMap::new();

        for (img_pk, asset) in (1i64..).zip(assets.iter()) {
            let rel = asset_export_rel_path(asset)?;
            let ep_uri = asset
                .locations
                .iter()
                .find(|l| l.present)
                .or_else(|| asset.locations.first())
                .map(|l| l.endpoint_uri.clone());
            let root_path = ep_uri
                .as_ref()
                .map(file_uri_to_local_string)
                .unwrap_or_default();
            let parent_dir = rel.parent_dir().to_owned();

            let loc_pk = if let Some(&pk) = loc_map.get(&(root_path.clone(), parent_dir.clone())) {
                pk
            } else {
                let pk = next_loc_pk;
                next_loc_pk += 1;
                conn.execute(
                    "INSERT INTO ZPATHLOCATION (Z_PK, ZRELATIVEPATH, ZMACROOTPATH) VALUES (?1, ?2, ?3)",
                    params![pk, parent_dir, root_path],
                )
                .map_err(|e| CatalogError::Io(format!("insert ZPATHLOCATION: {e}")))?;
                loc_map.insert((root_path, parent_dir.clone()), pk);
                pk
            };

            conn.execute(
                "INSERT INTO ZIMAGE (Z_PK, ZIMAGEFILENAME, ZIMAGELOCATION, ZUID, ZCAPTUREDATE, ZCAMERAMAKE, ZCAMERAMODEL, ZLENSMODEL)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    img_pk,
                    rel.file_name(),
                    loc_pk,
                    asset.id.to_hex(),
                    asset.metadata.capture_time,
                    asset.metadata.camera_make,
                    asset.metadata.camera_model,
                    asset.metadata.lens,
                ],
            )
            .map_err(|e| CatalogError::Io(format!("insert ZIMAGE: {e}")))?;

            for tag in &asset.metadata.tags {
                let mut parent_kw: Option<i64> = None;
                for seg in tag.segments() {
                    let key = (parent_kw, seg.to_owned());
                    let kpk = if let Some(&id) = kw_map.get(&key) {
                        id
                    } else {
                        let id = next_kw_pk;
                        next_kw_pk += 1;
                        conn.execute(
                            "INSERT INTO ZKEYWORD (Z_PK, ZNAME, ZPARENT) VALUES (?1, ?2, ?3)",
                            params![id, seg, parent_kw],
                        )
                        .map_err(|e| CatalogError::Io(format!("insert ZKEYWORD: {e}")))?;
                        kw_map.insert(key, id);
                        id
                    };
                    parent_kw = Some(kpk);
                }
                if let Some(leaf_pk) = parent_kw {
                    conn.execute(
                        "INSERT INTO ZIMAGEKEYWORD (ZIMAGE, ZKEYWORD) VALUES (?1, ?2)",
                        params![img_pk, leaf_pk],
                    )
                    .map_err(|e| CatalogError::Io(format!("insert ZIMAGEKEYWORD: {e}")))?;
                }
            }

            let explicit_color = asset
                .metadata
                .color_label
                .as_ref()
                .and_then(capture_one_code_from_color)
                .map(i64::from);
            let color_code = if let Some(c) = explicit_color {
                Some(c)
            } else if asset.metadata.flag == Flag::Pick
                && opts.policy.capture_one_pick == CaptureOnePickMapping::SelectsAndGreenColorTag
            {
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Approximate,
                    field: "ZVARIANT.ZCOLOR".to_owned(),
                    asset_id: Some(asset.id),
                    path: Some(rel.to_string()),
                    message: "encoded Flag::Pick as Capture One Green color tag (4) per CaptureOnePickMapping::SelectsAndGreenColorTag".to_owned(),
                });
                Some(4)
            } else {
                None
            };
            let rating = (asset.metadata.rating.as_i8() >= 0)
                .then_some(i64::from(asset.metadata.rating.as_i8()));

            let mut vars: Vec<Variant> = if asset.variants.is_empty() {
                vec![Variant::master()]
            } else if opts.policy.virtual_copies == VirtualCopyPolicy::FlattenMasterOnly {
                if asset.variants.len() > 1 {
                    let omitted = asset.variants.len() - 1;
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Approximate,
                        field: "ZVARIANT".to_owned(),
                        asset_id: Some(asset.id),
                        path: Some(rel.to_string()),
                        message: format!(
                            "flattened {omitted} non-master virtual copy variant(s) per VirtualCopyPolicy::FlattenMasterOnly"
                        ),
                    });
                }
                let master = asset
                    .variants
                    .values()
                    .find(|v| v.is_master)
                    .or_else(|| asset.variants.values().next())
                    .cloned()
                    .unwrap_or_else(Variant::master);
                vec![master]
            } else {
                asset.variants.values().cloned().collect()
            };
            vars.sort_by_key(|v| (!v.is_master, v.id.to_string()));

            if let Some(master) = vars.first()
                && (!master.edit_delta.is_empty() || master.foreign_passthrough.contains_key("cos"))
                && !opts.dry_run
                && let Some(db_parent) = target_db.parent()
            {
                let base = if parent_dir.is_empty() {
                    db_parent.to_path_buf()
                } else {
                    db_parent.join(&parent_dir)
                };
                let cos_path = base
                    .join("CaptureOne")
                    .join("Settings150")
                    .join(format!("{}.cos", rel.file_name()));
                let xml = render_cos_xml(asset, master, opts.policy.parametric_edits, report);
                write_atomic(&cos_path, xml.as_bytes())?;
                report.sidecars_written += 1;
            }

            for (v_idx, var) in vars.iter().enumerate() {
                let var_pk = next_var_pk;
                next_var_pk += 1;
                conn.execute(
                    "INSERT INTO ZVARIANT (Z_PK, ZIMAGE, ZVARIANTINDEX, ZRATING, ZCOLOR, ZVARIANTNAME, ZISPRIMARY)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        var_pk,
                        img_pk,
                        v_idx as i64,
                        rating,
                        color_code,
                        var.name,
                        i64::from(var.is_master),
                    ],
                )
                .map_err(|e| CatalogError::Io(format!("insert ZVARIANT: {e}")))?;
                vref_to_pks.insert(
                    VariantRef {
                        asset_id: asset.id,
                        variant_id: var.id.clone(),
                    },
                    (var_pk, img_pk),
                );
            }
            report.assets_updated += 1;
        }

        let mut col_map: BTreeMap<CollectionId, i64> = BTreeMap::new();
        for (idx, col) in collections.iter().enumerate() {
            col_map.insert(col.id.clone(), (idx + 1) as i64);
        }
        for (idx, col) in collections.iter().enumerate() {
            let pk = (idx + 1) as i64;
            let parent_pk = col.parent_id.as_ref().and_then(|p| col_map.get(p).copied());
            let kind_str = match col.role {
                CollectionRole::Project => "project",
                CollectionRole::Group => "group",
                CollectionRole::Set => "set",
                CollectionRole::SmartAlbum => "smart",
                CollectionRole::Album => "album",
            };
            let query_json = match &col.kind {
                CollectionKind::Smart { query } => Some(serde_json::to_string(query)?),
                _ => None,
            };
            conn.execute(
                "INSERT INTO ZCOLLECTION (Z_PK, ZNAME, ZPARENT, ZKIND, ZSORTORDER, ZQUERY)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    pk,
                    col.name,
                    parent_pk,
                    kind_str,
                    col.sort_order,
                    query_json
                ],
            )
            .map_err(|e| CatalogError::Io(format!("insert ZCOLLECTION: {e}")))?;

            if let CollectionKind::Static { items } = &col.kind {
                for (pos, item) in items.iter().enumerate() {
                    if let Some(&(vpk, ipk)) = vref_to_pks.get(item) {
                        conn.execute(
                            "INSERT INTO ZCOLLECTIONIMAGE (ZCOLLECTION, ZVARIANT, ZIMAGE, ZSORTORDER)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![pk, vpk, ipk, pos as i64],
                        )
                        .map_err(|e| CatalogError::Io(format!("insert ZCOLLECTIONIMAGE: {e}")))?;
                    }
                }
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
