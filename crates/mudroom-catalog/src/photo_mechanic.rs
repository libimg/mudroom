use std::{collections::BTreeMap, path::PathBuf};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use serde::{Deserialize, Serialize};

use crate::{
    adapter::{
        CatalogExporter, CatalogImporter, ConversionDirection, ConversionReport, ExportOptions,
        ExportTarget, FidelityTier, FieldDiagnostic, ImportOptions, ImportOutput, ImportSource,
        ParametricEditPolicy,
    },
    common::{
        ImportedAssetInfo, NS_PHOTOSHOP, PASSTHROUGH_XMP_FOREIGN_KEY, XmpForeignEnvelope,
        apply_sidecar_to_state, collect_xmp_files_in_dir, dir_endpoint_uri,
        existing_or_master_variant, export_assets_to_xmp_dir, foreign_scalar_value,
        hash_file_blake3, load_best_sidecar_for_asset, make_event, mark_asset_surrogate,
        non_empty_parent, normalize_color_label_for_policy, now_unix_ms, offline_surrogate_id,
        probe_xmp_paired_media, remove_foreign_attr, remove_foreign_children, sanitize_rel_path,
        upsert_foreign_attr,
    },
    crdt::{CatalogOp, CatalogState, HlcClock},
    error::{CatalogError, Result, read_limited_string},
    model::{Asset, AssetKey, ColorLabel, CropRect, Flag, LocationBinding},
    xmp::{DEFAULT_MAX_XMP_BYTES, XmpSidecar},
};

/// Camera Bits Photo Mechanic XMP namespace (`photomechanic:`).
pub const NS_PHOTOMECHANIC: &str = "http://ns.camerabits.com/photomechanic/1.0/";

const PASSTHROUGH_PM_KEY: &str = "photomechanic";

/// Pure `<stem>.xmp` bidirectional adapter for **Photo Mechanic** (IPTC stationery, `photoshop:Urgency`, `photomechanic:*`).
#[derive(Debug, Default, Clone, Copy)]
pub struct PhotoMechanicAdapter;

/// Maps Photo Mechanic `photoshop:Urgency` / `photomechanic:ColorClass` (`0..=8`) to [`ColorLabel`].
pub fn photo_mechanic_color_from_urgency(urgency: i64) -> Option<ColorLabel> {
    let name = match urgency {
        1 => "Red",
        2 => "Orange",
        3 => "Yellow",
        4 => "Green",
        5 => "Blue",
        6 => "Purple",
        7 => "Pink",
        8 => "Gray",
        _ => return None,
    };
    ColorLabel::parse(name).ok()
}

/// Maps a [`ColorLabel`] to Photo Mechanic `photoshop:Urgency` / `photomechanic:ColorClass` (`0..=8`).
pub fn photo_mechanic_urgency_from_color(label: &ColorLabel) -> Option<u8> {
    match label.canonical_key().as_str() {
        "none" => Some(0),
        "red" => Some(1),
        "orange" => Some(2),
        "yellow" => Some(3),
        "green" => Some(4),
        "blue" => Some(5),
        "purple" => Some(6),
        "pink" | "magenta" => Some(7),
        "gray" | "grey" => Some(8),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PmPassthrough {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    color_class: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    attrs: BTreeMap<String, String>,
}

impl CatalogImporter for PhotoMechanicAdapter {
    fn format_id(&self) -> &'static str {
        "photo_mechanic"
    }

    fn import(&self, source: &ImportSource, opts: &ImportOptions) -> Result<ImportOutput> {
        let mut report = ConversionReport::new(
            CatalogImporter::format_id(self),
            ConversionDirection::Import,
            false,
        );
        report.attach_policy(&opts.policy);

        let items: Vec<(RelPath, String, Option<PathBuf>, Option<EndpointUri>)> = match source {
            ImportSource::Sidecars(pairs) => pairs
                .iter()
                .map(|(rel, xml)| (rel.clone(), xml.clone(), None, None))
                .collect(),
            ImportSource::Bytes { name, data } => {
                let xml = std::str::from_utf8(data).map_err(|e| {
                    CatalogError::InvalidXmp(format!("Photo Mechanic XMP must be UTF-8: {e}"))
                })?;
                vec![(sanitize_rel_path(name)?, xml.to_owned(), None, None)]
            }
            ImportSource::Path(path) => {
                if !path.exists() {
                    return Err(CatalogError::NotFound(format!(
                        "Photo Mechanic source '{}' does not exist",
                        path.display()
                    )));
                }
                if path.is_file() {
                    if !path
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("xmp"))
                    {
                        let parent = non_empty_parent(path);
                        let ep = dir_endpoint_uri(parent)?;
                        let fname = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .ok_or_else(|| CatalogError::InvalidPath("missing filename".into()))?;
                        let media_rel = RelPath::parse(&fname)?;
                        let (asset_id, _) = hash_file_blake3(path)?;
                        let Some((xmp_rel, sidecar)) = load_best_sidecar_for_asset(
                            parent,
                            &media_rel,
                            Some(asset_id),
                            &opts.policy,
                            &mut report,
                        )?
                        else {
                            return Err(CatalogError::NotFound(format!(
                                "no .xmp sidecar found for '{}'",
                                path.display()
                            )));
                        };
                        let chosen = parent.join(xmp_rel.file_name());
                        let xml = sidecar.to_xml_string()?;
                        vec![(xmp_rel, xml, Some(chosen), Some(ep))]
                    } else {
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
                        vec![(rel, xml, Some(path.clone()), Some(ep))]
                    }
                } else {
                    let ep = dir_endpoint_uri(path)?;
                    let xmp_paths = collect_xmp_files_in_dir(path)?;
                    let mut out = Vec::with_capacity(xmp_paths.len());
                    for p in xmp_paths {
                        let rel_os = p
                            .strip_prefix(path)
                            .map_err(|e| CatalogError::Io(e.to_string()))?;
                        let rel = sanitize_rel_path(&rel_os.to_string_lossy())?;
                        let xml = read_limited_string(&p, "XMP", DEFAULT_MAX_XMP_BYTES)?;
                        out.push((rel, xml, Some(p), Some(ep.clone())));
                    }
                    out
                }
            }
            ImportSource::Uri(_) => {
                return Err(CatalogError::invalid_field(
                    "source",
                    "photo_mechanic adapter expects a local Path, Sidecars, or Bytes source",
                ));
            }
        };

        import_pm_sidecars(items, opts, &mut report)
    }
}

impl CatalogExporter for PhotoMechanicAdapter {
    fn format_id(&self) -> &'static str {
        "photo_mechanic"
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

        let root_dir = match target {
            ExportTarget::Path(p) => Some(p.as_path()),
            ExportTarget::DryRun => None,
            ExportTarget::Uri(_) => {
                return Err(CatalogError::invalid_field(
                    "target",
                    "photo_mechanic adapter expects a local Path or DryRun target",
                ));
            }
        };

        let mut pm_opts = opts.clone();
        pm_opts.dry_run = dry_run;
        // Preserve Auto collision promotion while defaulting single files to `<stem>.xmp`.
        let _ = export_assets_to_xmp_dir(
            catalog,
            root_dir,
            &pm_opts,
            false,
            |asset, sidecar, rep| decorate_pm_sidecar(asset, sidecar, &pm_opts, rep),
            &mut report,
        )?;
        Ok(report)
    }
}

fn import_pm_sidecars(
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
                // Hash sidecar's paired path if present, otherwise deterministic surrogate.
                if let Some(ref p) = disk_path
                    && media_present
                    && let Some(parent) = p.parent()
                    && let Ok((id, _)) = hash_file_blake3(&parent.join(media_rel.file_name()))
                {
                    (id, false)
                } else {
                    let id = offline_surrogate_id("photo_mechanic", media_rel.as_str());
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: "mudroom:Blake3".to_owned(),
                        asset_id: Some(id),
                        path: Some(rel.to_string()),
                        message: "no physical media or mudroom:Blake3; assigned deterministic offline surrogate ID".to_owned(),
                    });
                    (id, true)
                }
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

        let mut ctx = PmApplyCtx {
            state: &mut state,
            clock: &mut clock,
            now_ms,
            opts,
            report,
        };
        apply_pm_fields(&mut ctx, asset_id, rel.as_str(), &sidecar)?;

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

struct PmApplyCtx<'a> {
    state: &'a mut CatalogState,
    clock: &'a mut HlcClock,
    now_ms: i64,
    opts: &'a ImportOptions,
    report: &'a mut ConversionReport,
}

fn apply_pm_fields(
    ctx: &mut PmApplyCtx<'_>,
    asset_id: AssetId,
    path_ctx: &str,
    sidecar: &XmpSidecar,
) -> Result<()> {
    let mut variant = existing_or_master_variant(ctx.state, asset_id);

    // 1. photomechanic:Tagged <-> Flag::Pick
    if let Some(tagged) = foreign_scalar_value(sidecar, NS_PHOTOMECHANIC, "Tagged") {
        let is_tagged = tagged.eq_ignore_ascii_case("true") || tagged == "1";
        let flag = if is_tagged { Flag::Pick } else { Flag::None };
        if (sidecar.metadata.flag == Flag::None && flag != Flag::None)
            || (!is_tagged && sidecar.metadata.flag == Flag::Pick)
        {
            let ev = make_event(ctx.clock, ctx.now_ms, CatalogOp::SetFlag { asset_id, flag })?;
            ctx.state.apply_event(&ev)?;
        }
    }

    // 2. photomechanic:ColorClass / photoshop:Urgency <-> xmp:Label
    let pm_color_class = foreign_scalar_value(sidecar, NS_PHOTOMECHANIC, "ColorClass");
    let ps_urgency = foreign_scalar_value(sidecar, NS_PHOTOSHOP, "Urgency");
    let raw_urgency = pm_color_class.as_deref().or(ps_urgency.as_deref());
    if sidecar.metadata.color_label.is_none()
        && let Some(raw_u) = raw_urgency
        && let Ok(code) = raw_u.trim().parse::<i64>()
        && let Some(lbl) = photo_mechanic_color_from_urgency(code)
    {
        let norm = normalize_color_label_for_policy(
            lbl.as_str(),
            ctx.opts.policy.color_labels,
            false,
            ctx.report,
            Some(asset_id),
            "photoshop:Urgency",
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

    // 3. photomechanic:Crop* -> Approximate EditDelta.crop
    if ctx.opts.policy.parametric_edits != ParametricEditPolicy::PassthroughOnly
        && let Some((crop, angle)) = parse_pm_crop(sidecar)?
    {
        variant.edit_delta.crop = Some(crop);
        if let Some(a) = angle {
            variant.edit_delta.rotation_deg = Some(a);
        }
        ctx.report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Approximate,
            field: "photomechanic:Crop".to_owned(),
            asset_id: Some(asset_id),
            path: Some(path_ctx.to_owned()),
            message: "mapped Photo Mechanic crop bounds to approximate EditDelta.crop".to_owned(),
        });
    }

    // 4. Unmapped photomechanic:* fields -> Passthrough
    let mut pm_pass = PmPassthrough {
        color_class: pm_color_class.or(ps_urgency),
        attrs: BTreeMap::new(),
    };
    for attr in &sidecar.foreign_attrs {
        if attr.namespace.as_deref() == Some(NS_PHOTOMECHANIC)
            && !matches!(
                attr.local_name.as_str(),
                "Tagged"
                    | "ColorClass"
                    | "CropTop"
                    | "CropLeft"
                    | "CropBottom"
                    | "CropRight"
                    | "CropAngle"
            )
        {
            pm_pass
                .attrs
                .insert(attr.local_name.clone(), attr.value.clone());
        }
    }
    if !pm_pass.attrs.is_empty() {
        ctx.report.push_diagnostic(FieldDiagnostic {
            tier: FidelityTier::Passthrough,
            field: "photomechanic:*".to_owned(),
            asset_id: Some(asset_id),
            path: Some(path_ctx.to_owned()),
            message: format!(
                "preserved {} photomechanic:* attribute(s) verbatim",
                pm_pass.attrs.len()
            ),
        });
    }
    if pm_pass.color_class.is_some() || !pm_pass.attrs.is_empty() {
        variant.foreign_passthrough.insert(
            PASSTHROUGH_PM_KEY.to_owned(),
            serde_json::to_string(&pm_pass)?,
        );
    }
    if let Some(env) = XmpForeignEnvelope::from_sidecar(sidecar)
        && !env.is_empty()
    {
        variant.foreign_passthrough.insert(
            PASSTHROUGH_XMP_FOREIGN_KEY.to_owned(),
            serde_json::to_string(&env)?,
        );
    }

    if !variant.edit_delta.is_empty() || !variant.foreign_passthrough.is_empty() {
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

fn parse_pm_crop(sidecar: &XmpSidecar) -> Result<Option<(CropRect, Option<f64>)>> {
    let f = |k: &str| -> Option<f64> {
        foreign_scalar_value(sidecar, NS_PHOTOMECHANIC, k).and_then(|v| v.parse::<f64>().ok())
    };
    let top = f("CropTop");
    let left = f("CropLeft");
    let bottom = f("CropBottom");
    let right = f("CropRight");
    let angle = f("CropAngle");
    if let (Some(t), Some(l), Some(b), Some(r)) = (top, left, bottom, right) {
        let crop = CropRect {
            left: l,
            top: t,
            right: r,
            bottom: b,
            angle_deg: angle.unwrap_or(0.0),
        };
        crop.validate()?;
        return Ok(Some((crop, angle)));
    }
    Ok(None)
}

fn decorate_pm_sidecar(
    asset: &Asset,
    sidecar: &mut XmpSidecar,
    opts: &ExportOptions,
    report: &mut ConversionReport,
) -> Result<()> {
    sidecar
        .namespaces
        .entry("photomechanic".to_owned())
        .or_insert_with(|| NS_PHOTOMECHANIC.to_owned());
    sidecar
        .namespaces
        .entry("photoshop".to_owned())
        .or_insert_with(|| NS_PHOTOSHOP.to_owned());

    // 1. photomechanic:Tagged
    match asset.metadata.flag {
        Flag::Pick => {
            remove_foreign_children(sidecar, NS_PHOTOMECHANIC, "Tagged");
            upsert_foreign_attr(
                &mut sidecar.foreign_attrs,
                "photomechanic",
                NS_PHOTOMECHANIC,
                "Tagged",
                "True",
            );
        }
        Flag::None => {
            remove_foreign_children(sidecar, NS_PHOTOMECHANIC, "Tagged");
            upsert_foreign_attr(
                &mut sidecar.foreign_attrs,
                "photomechanic",
                NS_PHOTOMECHANIC,
                "Tagged",
                "False",
            );
        }
        Flag::Reject => {
            remove_foreign_children(sidecar, NS_PHOTOMECHANIC, "Tagged");
            upsert_foreign_attr(
                &mut sidecar.foreign_attrs,
                "photomechanic",
                NS_PHOTOMECHANIC,
                "Tagged",
                "False",
            );
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "photomechanic:Tagged".to_owned(),
                asset_id: Some(asset.id),
                path: None,
                message: "Photo Mechanic boolean Tagged cannot represent Flag::Reject natively; preserved mudroom:Flag='reject'".to_owned(),
            });
        }
    }

    // 2. photoshop:Urgency & photomechanic:ColorClass — always clear/zero stale urgency when label is None
    remove_foreign_children(sidecar, NS_PHOTOSHOP, "Urgency");
    remove_foreign_children(sidecar, NS_PHOTOMECHANIC, "ColorClass");
    if let Some(ref lbl) = sidecar.metadata.color_label
        && let Some(u) = photo_mechanic_urgency_from_color(lbl)
    {
        if lbl.canonical_key() == "magenta" {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "photoshop:Urgency".to_owned(),
                asset_id: Some(asset.id),
                path: None,
                message: "mapped Magenta -> Photo Mechanic urgency 7 (Pink)".to_owned(),
            });
        }
        upsert_foreign_attr(
            &mut sidecar.foreign_attrs,
            "photoshop",
            NS_PHOTOSHOP,
            "Urgency",
            u.to_string(),
        );
        upsert_foreign_attr(
            &mut sidecar.foreign_attrs,
            "photomechanic",
            NS_PHOTOMECHANIC,
            "ColorClass",
            u.to_string(),
        );
    } else {
        remove_foreign_attr(&mut sidecar.foreign_attrs, NS_PHOTOSHOP, "Urgency");
        remove_foreign_attr(&mut sidecar.foreign_attrs, NS_PHOTOMECHANIC, "ColorClass");
    }

    // 3. Crop + Passthrough
    let master = asset
        .variants
        .values()
        .find(|v| v.is_master)
        .or_else(|| asset.variants.values().next());
    if let Some(var) = master {
        if let Some(raw_pm) = var.foreign_passthrough.get(PASSTHROUGH_PM_KEY)
            && let Ok(pm_pass) = serde_json::from_str::<PmPassthrough>(raw_pm)
        {
            for (k, v) in pm_pass.attrs {
                if !matches!(k.as_str(), "Tagged" | "ColorClass")
                    && sidecar.foreign_attribute(NS_PHOTOMECHANIC, &k).is_none()
                {
                    upsert_foreign_attr(
                        &mut sidecar.foreign_attrs,
                        "photomechanic",
                        NS_PHOTOMECHANIC,
                        &k,
                        v,
                    );
                }
            }
        }
        if opts.policy.parametric_edits != ParametricEditPolicy::PassthroughOnly
            && let Some(crop) = &var.edit_delta.crop
        {
            for (k, val) in [
                ("CropTop", format!("{}", crop.top)),
                ("CropLeft", format!("{}", crop.left)),
                ("CropBottom", format!("{}", crop.bottom)),
                ("CropRight", format!("{}", crop.right)),
                (
                    "CropAngle",
                    format!("{}", var.edit_delta.rotation_deg.unwrap_or(crop.angle_deg)),
                ),
            ] {
                remove_foreign_children(sidecar, NS_PHOTOMECHANIC, k);
                upsert_foreign_attr(
                    &mut sidecar.foreign_attrs,
                    "photomechanic",
                    NS_PHOTOMECHANIC,
                    k,
                    val,
                );
            }
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Approximate,
                field: "photomechanic:Crop".to_owned(),
                asset_id: Some(asset.id),
                path: None,
                message: "exported EditDelta.crop to approximate photomechanic:Crop*".to_owned(),
            });
        }
    }

    Ok(())
}
