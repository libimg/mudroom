use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use mudroom_core::{AssetId, RelPath};
use roxmltree::{Document, Node, NodeType, ParsingOptions};
use serde::{Deserialize, Serialize};

use crate::{
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        ActorId, Asset, AssetMetadata, ColorLabel, EditDelta, FaceRegion, Flag, Orientation,
        PersonId, Rating, RegionId, RegionKind, RegionRect, RegionSubject, TagKey, TagPath,
        TagProvenance, TypedTagEntry, Variant,
    },
};

/// Maximum XMP sidecar size accepted by [`XmpSidecar::parse`] (16 MiB).
pub const DEFAULT_MAX_XMP_BYTES: usize = 16 * 1024 * 1024;

/// Adobe XMP meta wrapper namespace.
pub const NS_X: &str = "adobe:ns:meta/";
/// RDF syntax namespace.
pub const NS_RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
/// Basic XMP namespace (`xmp:Rating`, `xmp:Label`).
pub const NS_XMP: &str = "http://ns.adobe.com/xap/1.0/";
/// Dublin Core namespace (`dc:title`, `dc:description`, `dc:creator`, `dc:rights`, `dc:subject`).
pub const NS_DC: &str = "http://purl.org/dc/elements/1.1/";
/// Adobe Lightroom namespace (`lr:hierarchicalSubject`).
pub const NS_LR: &str = "http://ns.adobe.com/lightroom/1.0/";
/// EXIF namespace (`exif:DateTimeOriginal`).
pub const NS_EXIF: &str = "http://ns.adobe.com/exif/1.0/";
/// TIFF namespace (`tiff:Orientation`).
pub const NS_TIFF: &str = "http://ns.adobe.com/tiff/1.0/";
/// MWG Regions XMP namespace (`mwg-rs:Regions`).
pub const NS_MWG_RS: &str = "http://www.metadataworkinggroup.com/schemas/regions/";
/// Adobe XMP Area structured value namespace (`stArea:`).
pub const NS_STAREA: &str = "http://ns.adobe.com/xmp/sType/Area#";
/// Adobe XMP Dimensions structured value namespace (`stDim:`).
pub const NS_STDIM: &str = "http://ns.adobe.com/xmp/sType/Dimensions#";
/// Mudroom canonical XMP extension namespace.
pub const NS_MUDROOM: &str = "https://libimg.github.io/mudroom/ns/1.0/";
/// Built-in XML namespace (`xml:lang`).
pub const NS_XML: &str = "http://www.w3.org/XML/1998/namespace";

const DEFAULT_XPACKET_BEGIN: &str = "begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"";
const DEFAULT_XPACKET_END: &str = "end=\"w\"";

/// Preserved unmapped XML attribute on `<rdf:Description>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignAttribute {
    /// Original namespace prefix (e.g. `"crs"` or `"photomechanic"`).
    pub prefix: Option<String>,
    /// Resolved XML namespace URI.
    pub namespace: Option<String>,
    /// Local attribute name.
    pub local_name: String,
    /// Decoded attribute value.
    pub value: String,
}

/// Strategy for naming `.xmp` sidecars relative to an image file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidecarNaming {
    /// `<stem>.xmp` (Lightroom / Photo Mechanic default).
    #[default]
    Stem,
    /// `<file>.<ext>.xmp` (darktable / digiKam / collision-safe RAW+JPEG).
    FileWithExt,
    /// Prefer `<stem>.xmp`, automatically switching to `<file>.<ext>.xmp` if the stem collides.
    Auto,
}

/// Conflict detected when both `<stem>.xmp` and `<file>.<ext>.xmp` exist for the same asset and diverge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarConflict {
    /// Path to `<stem>.xmp`.
    pub stem_path: RelPath,
    /// Path to `<file>.<ext>.xmp`.
    pub full_path: RelPath,
    /// Names of differing canonical fields.
    pub differing_fields: Vec<String>,
}

/// Outcome of resolving candidate `.xmp` sidecars for a single image path.
#[derive(Debug, Clone, PartialEq)]
pub struct SidecarResolution {
    /// Recommended path for reading/writing this asset's sidecar.
    pub target_path: RelPath,
    /// Parsed sidecar from the active path if one existed for this asset.
    pub sidecar: Option<XmpSidecar>,
    /// Set if `<stem>.xmp` is owned by a different `blake3` asset (e.g. paired RAW vs JPEG).
    pub stem_owned_by_other: Option<AssetId>,
    /// Set if both `<stem>.xmp` and `<file>.<ext>.xmp` exist for this asset with differing fields.
    pub conflict: Option<SidecarConflict>,
}

/// Computes the `.xmp` sidecar relative path for `asset_path` under `naming`.
pub fn sidecar_rel_path(asset_path: &RelPath, naming: SidecarNaming) -> Result<RelPath> {
    let parent = asset_path.parent_dir();
    let sep = if parent.is_empty() { "" } else { "/" };
    let candidate = match naming {
        SidecarNaming::Stem | SidecarNaming::Auto => {
            let (stem, _) = asset_path.stem_and_ext();
            format!("{parent}{sep}{stem}.xmp")
        }
        SidecarNaming::FileWithExt => {
            let file_name = asset_path.file_name();
            format!("{parent}{sep}{file_name}.xmp")
        }
    };
    RelPath::parse(&candidate).map_err(Into::into)
}

/// Resolves `<stem>.xmp` vs `<file>.<ext>.xmp` cleanly without colliding `RAW + JPEG` pairs.
pub fn resolve_sidecars_for_asset(
    asset_path: &RelPath,
    asset_id: Option<AssetId>,
    candidates: &[(RelPath, &str)],
) -> Result<SidecarResolution> {
    let stem_path = sidecar_rel_path(asset_path, SidecarNaming::Stem)?;
    let full_path = sidecar_rel_path(asset_path, SidecarNaming::FileWithExt)?;

    let find_raw = |target: &RelPath| -> Option<&str> {
        candidates
            .iter()
            .find(|(p, _)| p == target)
            .map(|(_, s)| *s)
    };

    let stem_parsed = find_raw(&stem_path).map(XmpSidecar::parse).transpose()?;
    let full_parsed = if full_path != stem_path {
        find_raw(&full_path).map(XmpSidecar::parse).transpose()?
    } else {
        None
    };

    let stem_other = stem_parsed
        .as_ref()
        .and_then(|s| match (s.asset_id, asset_id) {
            (Some(found), Some(expected)) if found != expected => Some(found),
            _ => None,
        });

    if let Some(ref full) = full_parsed
        && let (Some(found), Some(expected)) = (full.asset_id, asset_id)
        && found != expected
    {
        return Err(CatalogError::Conflict(format!(
            "sidecar '{full_path}' is bound to different asset {found} (expected {expected})"
        )));
    }

    if let Some(other_id) = stem_other {
        if full_path == stem_path {
            return Err(CatalogError::Conflict(format!(
                "sidecar '{stem_path}' is bound to different asset {other_id} and extensionless path has no disambiguating <file>.<ext>.xmp"
            )));
        }
        return Ok(SidecarResolution {
            target_path: full_path,
            sidecar: full_parsed,
            stem_owned_by_other: Some(other_id),
            conflict: None,
        });
    }

    match (full_parsed, stem_parsed) {
        (Some(full), Some(stem)) => {
            let diffs = diff_canonical_fields(&full, &stem);
            let conflict = (!diffs.is_empty()).then(|| SidecarConflict {
                stem_path,
                full_path: full_path.clone(),
                differing_fields: diffs,
            });
            Ok(SidecarResolution {
                target_path: full_path,
                sidecar: Some(full),
                stem_owned_by_other: None,
                conflict,
            })
        }
        (Some(full), None) => Ok(SidecarResolution {
            target_path: full_path,
            sidecar: Some(full),
            stem_owned_by_other: None,
            conflict: None,
        }),
        (None, Some(stem)) => Ok(SidecarResolution {
            target_path: stem_path,
            sidecar: Some(stem),
            stem_owned_by_other: None,
            conflict: None,
        }),
        (None, None) => Ok(SidecarResolution {
            target_path: stem_path,
            sidecar: None,
            stem_owned_by_other: None,
            conflict: None,
        }),
    }
}

fn diff_canonical_fields(a: &XmpSidecar, b: &XmpSidecar) -> Vec<String> {
    let mut diffs = Vec::new();
    if a.asset_id != b.asset_id {
        diffs.push("mudroom:Blake3".to_owned());
    }
    if a.metadata.rating != b.metadata.rating {
        diffs.push("xmp:Rating".to_owned());
    }
    if a.metadata.flag != b.metadata.flag {
        diffs.push("mudroom:Flag".to_owned());
    }
    if a.metadata.color_label != b.metadata.color_label {
        diffs.push("xmp:Label".to_owned());
    }
    if a.metadata.title != b.metadata.title {
        diffs.push("dc:title".to_owned());
    }
    if a.metadata.description != b.metadata.description {
        diffs.push("dc:description".to_owned());
    }
    if a.metadata.creator != b.metadata.creator {
        diffs.push("dc:creator".to_owned());
    }
    if a.metadata.rights != b.metadata.rights {
        diffs.push("dc:rights".to_owned());
    }
    if a.metadata.tags != b.metadata.tags {
        diffs.push("dc:subject/lr:hierarchicalSubject".to_owned());
    }
    if a.metadata.typed_tags != b.metadata.typed_tags {
        diffs.push("mudroom:TypedTag".to_owned());
    }
    if a.metadata.rejected_tags != b.metadata.rejected_tags {
        diffs.push("mudroom:RejectedTag".to_owned());
    }
    if a.metadata.capture_time != b.metadata.capture_time {
        diffs.push("exif:DateTimeOriginal".to_owned());
    }
    if a.metadata.orientation != b.metadata.orientation {
        diffs.push("tiff:Orientation".to_owned());
    }
    if a.look_profile_id != b.look_profile_id {
        diffs.push("mudroom:LookProfileId".to_owned());
    }
    if a.edit_delta != b.edit_delta {
        diffs.push("mudroom:EditDelta".to_owned());
    }
    if a.variants != b.variants {
        diffs.push("mudroom:Variant".to_owned());
    }
    diffs
}

/// Lossless `.xmp` sidecar representation preserving foreign namespaces, attributes, and subtrees.
///
/// Note: For multi-lingual `rdf:Alt` text fields (`dc:title`, `dc:description`, `dc:rights`),
/// Mudroom currently extracts and rewrites the `x-default` (or first) `xml:lang` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct XmpSidecar {
    /// Content-addressed asset ID (`mudroom:Blake3`).
    pub asset_id: Option<AssetId>,
    /// Canonical MWG/IPTC/XMP metadata fields.
    pub metadata: AssetMetadata,
    /// Optional `mudroom:LookProfileId`.
    pub look_profile_id: Option<String>,
    /// Optional parametric recipe (`mudroom:EditDelta`).
    pub edit_delta: Option<EditDelta>,
    /// Optional virtual-copy variants (`mudroom:Variant`).
    pub variants: Vec<Variant>,
    /// Optional oriented pixel dimensions (`mwg-rs:AppliedToDimensions`).
    pub mwg_dimensions: Option<(u32, u32)>,
    /// Leading `<?xpacket ...?>` PI data.
    pub xpacket_begin: Option<String>,
    /// Trailing `<?xpacket ...?>` PI data.
    pub xpacket_end: Option<String>,
    /// Preserved `x:xmptk` attribute on `<x:xmpmeta>`.
    pub xmptk: Option<String>,
    /// Preserved `rdf:about` attribute on primary `<rdf:Description>`.
    pub rdf_about: String,
    /// Preserved `xmlns:<prefix>="<uri>"` declarations (`prefix -> uri`).
    pub namespaces: BTreeMap<String, String>,
    /// Preserved foreign attributes on primary `<rdf:Description>`.
    pub foreign_attrs: Vec<ForeignAttribute>,
    /// Preserved raw XML subtrees/comments inside primary `<rdf:Description>`.
    pub foreign_children: Vec<String>,
    /// Preserved raw XML `<rdf:Description>` blocks containing only foreign fields.
    pub foreign_descriptions: Vec<String>,
}

impl Default for XmpSidecar {
    fn default() -> Self {
        Self {
            asset_id: None,
            metadata: AssetMetadata::default(),
            look_profile_id: None,
            edit_delta: None,
            variants: Vec::new(),
            mwg_dimensions: None,
            xpacket_begin: Some(DEFAULT_XPACKET_BEGIN.to_owned()),
            xpacket_end: Some(DEFAULT_XPACKET_END.to_owned()),
            xmptk: Some("Mudroom XMP 1.0".to_owned()),
            rdf_about: String::new(),
            namespaces: default_namespaces(),
            foreign_attrs: Vec::new(),
            foreign_children: Vec::new(),
            foreign_descriptions: Vec::new(),
        }
    }
}

fn default_namespaces() -> BTreeMap<String, String> {
    let mut ns = BTreeMap::new();
    ns.insert("x".to_owned(), NS_X.to_owned());
    ns.insert("rdf".to_owned(), NS_RDF.to_owned());
    ns.insert("xmp".to_owned(), NS_XMP.to_owned());
    ns.insert("dc".to_owned(), NS_DC.to_owned());
    ns.insert("lr".to_owned(), NS_LR.to_owned());
    ns.insert("exif".to_owned(), NS_EXIF.to_owned());
    ns.insert("tiff".to_owned(), NS_TIFF.to_owned());
    ns.insert("mudroom".to_owned(), NS_MUDROOM.to_owned());
    ns
}

impl XmpSidecar {
    /// Builds an [`XmpSidecar`] from a canonical [`Asset`].
    pub fn from_asset(asset: &Asset) -> Self {
        let master = asset
            .variants
            .values()
            .find(|v| v.is_master)
            .or_else(|| asset.variants.values().next());
        let look_profile_id = master.and_then(|v| v.look_profile_id.clone());
        let edit_delta = master
            .filter(|v| !v.edit_delta.is_empty())
            .map(|v| v.edit_delta.clone());
        let variants: Vec<Variant> = asset.variants.values().cloned().collect();
        Self {
            asset_id: Some(asset.id),
            metadata: asset.metadata.clone(),
            look_profile_id,
            edit_delta,
            variants,
            ..Self::default()
        }
    }

    /// Updates this sidecar's Mudroom-managed fields from `asset` while keeping all foreign XML intact.
    pub fn update_from_asset(&mut self, asset: &Asset) {
        self.asset_id = Some(asset.id);
        self.metadata = asset.metadata.clone();
        let master = asset
            .variants
            .values()
            .find(|v| v.is_master)
            .or_else(|| asset.variants.values().next());
        self.look_profile_id = master.and_then(|v| v.look_profile_id.clone());
        self.edit_delta = master
            .filter(|v| !v.edit_delta.is_empty())
            .map(|v| v.edit_delta.clone());
        self.variants = asset.variants.values().cloned().collect();
    }

    /// Looks up a preserved foreign attribute value by `(namespace_uri, local_name)`.
    pub fn foreign_attribute(&self, namespace_uri: &str, local_name: &str) -> Option<&str> {
        self.foreign_attrs
            .iter()
            .find(|a| a.namespace.as_deref() == Some(namespace_uri) && a.local_name == local_name)
            .map(|a| a.value.as_str())
    }

    /// Returns preserved raw XML child subtrees from the primary `<rdf:Description>`.
    pub fn foreign_children_xml(&self) -> &[String] {
        &self.foreign_children
    }

    /// Returns preserved raw foreign `<rdf:Description>` blocks.
    pub fn foreign_descriptions_xml(&self) -> &[String] {
        &self.foreign_descriptions
    }

    /// Parses an `.xmp` sidecar from UTF-8 XML using [`DEFAULT_MAX_XMP_BYTES`].
    pub fn parse(xml: &str) -> Result<Self> {
        Self::parse_with_max_bytes(xml, DEFAULT_MAX_XMP_BYTES)
    }

    /// Parses an `.xmp` sidecar enforcing a maximum byte limit `max_bytes`.
    pub fn parse_with_max_bytes(xml: &str, max_bytes: usize) -> Result<Self> {
        if xml.len() > max_bytes {
            return Err(CatalogError::PayloadTooLarge {
                kind: "XMP".to_owned(),
                bytes: xml.len(),
                max_bytes,
            });
        }
        let doc = Document::parse_with_options(
            xml,
            ParsingOptions {
                allow_dtd: false,
                nodes_limit: 500_000,
            },
        )
        .map_err(|e| CatalogError::InvalidXml(e.to_string()))?;

        let mut xpacket_begin = None;
        let mut xpacket_end = None;
        for node in doc.root().children() {
            if let Some(pi) = node.pi()
                && pi.target == "xpacket"
                && let Some(val) = pi.value
            {
                if val.contains("begin=") && xpacket_begin.is_none() {
                    xpacket_begin = Some(val.to_owned());
                } else if val.contains("end=") {
                    xpacket_end = Some(val.to_owned());
                }
            }
        }

        let root_el = doc.root_element();
        let (xmpmeta_el, rdf_el) =
            if root_el.has_tag_name((NS_X, "xmpmeta")) || root_el.tag_name().name() == "xmpmeta" {
                let rdf = root_el
                    .children()
                    .find(|n| n.is_element() && is_rdf_element(*n, "RDF"))
                    .ok_or_else(|| {
                        CatalogError::InvalidXmp("missing rdf:RDF element inside x:xmpmeta".into())
                    })?;
                (Some(root_el), rdf)
            } else if is_rdf_element(root_el, "RDF") {
                (None, root_el)
            } else {
                return Err(CatalogError::InvalidXmp(format!(
                    "expected x:xmpmeta or rdf:RDF root element, found '{}'",
                    root_el.tag_name().name()
                )));
            };

        let mut namespaces = BTreeMap::new();
        if let Some(meta) = xmpmeta_el {
            collect_namespaces(meta, &mut namespaces);
        }
        collect_namespaces(rdf_el, &mut namespaces);

        let xmptk = xmpmeta_el.and_then(|m| {
            m.attribute((NS_X, "xmptk"))
                .or_else(|| m.attribute("xmptk"))
                .map(ToOwned::to_owned)
        });

        let descs: Vec<Node<'_, '_>> = rdf_el
            .children()
            .filter(|n| n.is_element() && is_rdf_element(*n, "Description"))
            .collect();
        if descs.is_empty() {
            return Err(CatalogError::InvalidXmp(
                "rdf:RDF contains no rdf:Description element".into(),
            ));
        }

        let mut sidecar = Self {
            xpacket_begin,
            xpacket_end,
            xmptk,
            namespaces,
            ..Self::default()
        };

        let mut raw_hierarchical_tags: Vec<String> = Vec::new();
        let mut raw_flat_subjects: Vec<String> = Vec::new();
        let any_managed = descs.iter().copied().any(desc_has_managed_fields);
        let mut primary_taken = false;

        for desc in descs {
            let has_managed = desc_has_managed_fields(desc);
            if !primary_taken && (has_managed || !any_managed) {
                primary_taken = true;
                collect_namespaces(desc, &mut sidecar.namespaces);
                sidecar.rdf_about = desc
                    .attribute((NS_RDF, "about"))
                    .or_else(|| desc.attribute("about"))
                    .unwrap_or("")
                    .to_owned();
                let mut f_attrs = Vec::new();
                let mut f_children = Vec::new();
                parse_description(
                    xml,
                    desc,
                    &mut sidecar,
                    &mut f_attrs,
                    &mut f_children,
                    &mut raw_hierarchical_tags,
                    &mut raw_flat_subjects,
                )?;
                sidecar.foreign_attrs = f_attrs;
                sidecar.foreign_children = f_children;
            } else if !has_managed {
                sidecar
                    .foreign_descriptions
                    .push(xml[desc.range()].to_owned());
            } else {
                // Secondary description also has managed fields: apply managed fields to sidecar,
                // and preserve any remaining foreign attrs/children in an isolated <rdf:Description>.
                let mut f_attrs = Vec::new();
                let mut f_children = Vec::new();
                parse_description(
                    xml,
                    desc,
                    &mut sidecar,
                    &mut f_attrs,
                    &mut f_children,
                    &mut raw_hierarchical_tags,
                    &mut raw_flat_subjects,
                )?;
                if !f_attrs.is_empty() || !f_children.is_empty() {
                    let rendered = render_secondary_foreign_description(
                        desc,
                        &sidecar.namespaces,
                        &f_attrs,
                        &f_children,
                    );
                    sidecar.foreign_descriptions.push(rendered);
                }
            }
        }

        reconcile_tags(
            &raw_hierarchical_tags,
            &raw_flat_subjects,
            &mut sidecar.metadata.tags,
        )?;
        sidecar.metadata.validate()?;
        Ok(sidecar)
    }

    /// Serializes this sidecar into valid, entity-escaped UTF-8 XMP preserving all foreign namespaces/subtrees.
    pub fn to_xml_string(&self) -> Result<String> {
        self.metadata.validate()?;
        if let Some(ed) = &self.edit_delta {
            ed.validate()?;
        }
        for v in &self.variants {
            v.validate()?;
        }

        // Validate XML 1.0 character constraints & xpacket safety before emitting.
        if let Some(begin) = &self.xpacket_begin {
            validate_xpacket("xpacket_begin", begin)?;
        }
        if let Some(end) = &self.xpacket_end {
            validate_xpacket("xpacket_end", end)?;
        }
        validate_xml_chars("rdf_about", &self.rdf_about)?;
        if let Some(tk) = &self.xmptk {
            validate_xml_chars("xmptk", tk)?;
        }
        if let Some(label) = &self.metadata.color_label {
            validate_xml_chars("xmp:Label", label.as_str())?;
        }
        if let Some(title) = &self.metadata.title {
            validate_xml_chars("dc:title", title)?;
        }
        if let Some(desc) = &self.metadata.description {
            validate_xml_chars("dc:description", desc)?;
        }
        if let Some(rights) = &self.metadata.rights {
            validate_xml_chars("dc:rights", rights)?;
        }
        for c in &self.metadata.creator {
            validate_xml_chars("dc:creator", c)?;
        }
        for t in &self.metadata.tags {
            validate_xml_chars("tag", t.as_str())?;
        }
        if let Some(ct) = &self.metadata.capture_time {
            validate_xml_chars("exif:DateTimeOriginal", ct)?;
        }
        if let Some(lp) = &self.look_profile_id {
            validate_xml_chars("mudroom:LookProfileId", lp)?;
        }
        for attr in &self.foreign_attrs {
            validate_xml_chars("foreign_attr", &attr.value)?;
        }

        let exportable_regions: Vec<&FaceRegion> = self
            .metadata
            .face_regions
            .iter()
            .filter(|r| is_exportable_mwg_region(r))
            .collect();

        let mut ns_map = self.namespaces.clone();
        let p_x = allocate_managed_prefix("x", NS_X, &mut ns_map);
        let p_rdf = allocate_managed_prefix("rdf", NS_RDF, &mut ns_map);
        let p_xmp = allocate_managed_prefix("xmp", NS_XMP, &mut ns_map);
        let p_dc = allocate_managed_prefix("dc", NS_DC, &mut ns_map);
        let p_lr = allocate_managed_prefix("lr", NS_LR, &mut ns_map);
        let p_exif = allocate_managed_prefix("exif", NS_EXIF, &mut ns_map);
        let p_tiff = allocate_managed_prefix("tiff", NS_TIFF, &mut ns_map);
        let p_mr = allocate_managed_prefix("mudroom", NS_MUDROOM, &mut ns_map);
        let mwg_prefixes = if !exportable_regions.is_empty() {
            Some((
                allocate_managed_prefix("mwg-rs", NS_MWG_RS, &mut ns_map),
                allocate_managed_prefix("stArea", NS_STAREA, &mut ns_map),
                allocate_managed_prefix("stDim", NS_STDIM, &mut ns_map),
            ))
        } else {
            None
        };

        let mut out = String::with_capacity(1024);
        if let Some(begin) = &self.xpacket_begin {
            out.push_str("<?xpacket ");
            out.push_str(begin);
            out.push_str("?>\n");
        }

        out.push('<');
        out.push_str(&p_x);
        out.push_str(":xmpmeta xmlns:");
        out.push_str(&p_x);
        out.push_str("=\"");
        out.push_str(NS_X);
        out.push('"');
        if let Some(tk) = &self.xmptk {
            out.push(' ');
            out.push_str(&p_x);
            out.push_str(":xmptk=\"");
            out.push_str(&escape_xml_attr(tk));
            out.push('"');
        }
        out.push_str(">\n");

        // Declare all namespaces on rdf:RDF so both primary and foreign rdf:Description blocks inherit them.
        out.push_str(" <");
        out.push_str(&p_rdf);
        out.push_str(":RDF xmlns:");
        out.push_str(&p_rdf);
        out.push_str("=\"");
        out.push_str(NS_RDF);
        out.push('"');
        for (pfx, uri) in &ns_map {
            if pfx == &p_x || pfx == &p_rdf {
                continue;
            }
            out.push_str(" xmlns:");
            out.push_str(pfx);
            out.push_str("=\"");
            out.push_str(&escape_xml_attr(uri));
            out.push('"');
        }
        out.push_str(">\n");

        out.push_str("  <");
        out.push_str(&p_rdf);
        out.push_str(":Description ");
        out.push_str(&p_rdf);
        out.push_str(":about=\"");
        out.push_str(&escape_xml_attr(&self.rdf_about));
        out.push('"');

        if self.metadata.rating != Rating::UNRATED {
            out.push_str(&format!(
                " {p_xmp}:Rating=\"{}\"",
                self.metadata.rating.as_i8()
            ));
        }
        if let Some(label) = &self.metadata.color_label {
            out.push(' ');
            out.push_str(&p_xmp);
            out.push_str(":Label=\"");
            out.push_str(&escape_xml_attr(label.as_str()));
            out.push('"');
        }
        if let Some(ct) = &self.metadata.capture_time {
            out.push(' ');
            out.push_str(&p_exif);
            out.push_str(":DateTimeOriginal=\"");
            out.push_str(&escape_xml_attr(ct));
            out.push('"');
        }
        if let Some(ori) = self.metadata.orientation {
            out.push_str(&format!(" {p_tiff}:Orientation=\"{}\"", ori.as_u8()));
        }
        if let Some(id) = self.asset_id {
            out.push(' ');
            out.push_str(&p_mr);
            out.push_str(":Blake3=\"");
            out.push_str(&id.to_hex());
            out.push('"');
        }
        if self.metadata.flag != Flag::None {
            out.push(' ');
            out.push_str(&p_mr);
            out.push_str(":Flag=\"");
            out.push_str(self.metadata.flag.as_str());
            out.push('"');
        }
        if let Some(lp) = &self.look_profile_id {
            out.push(' ');
            out.push_str(&p_mr);
            out.push_str(":LookProfileId=\"");
            out.push_str(&escape_xml_attr(lp));
            out.push('"');
        }

        for attr in &self.foreign_attrs {
            let qname = format_attr_qname(attr, &ns_map);
            out.push(' ');
            out.push_str(&qname);
            out.push_str("=\"");
            out.push_str(&escape_xml_attr(&attr.value));
            out.push('"');
        }

        let mut children_buf = String::new();
        if let Some(title) = &self.metadata.title {
            write_lang_alt(&mut children_buf, &p_rdf, &format!("{p_dc}:title"), title);
        }
        if let Some(desc) = &self.metadata.description {
            write_lang_alt(
                &mut children_buf,
                &p_rdf,
                &format!("{p_dc}:description"),
                desc,
            );
        }
        if let Some(rights) = &self.metadata.rights {
            write_lang_alt(&mut children_buf, &p_rdf, &format!("{p_dc}:rights"), rights);
        }
        if !self.metadata.creator.is_empty() {
            write_rdf_list(
                &mut children_buf,
                &p_rdf,
                &format!("{p_dc}:creator"),
                &format!("{p_rdf}:Seq"),
                &self.metadata.creator,
            );
        }
        if !self.metadata.tags.is_empty() {
            let leaves: BTreeSet<&str> = self.metadata.tags.iter().map(TagPath::leaf).collect();
            let flat: Vec<String> = leaves.into_iter().map(ToOwned::to_owned).collect();
            let hier: Vec<String> = self.metadata.tags.iter().map(ToString::to_string).collect();
            write_rdf_list(
                &mut children_buf,
                &p_rdf,
                &format!("{p_dc}:subject"),
                &format!("{p_rdf}:Bag"),
                &flat,
            );
            write_rdf_list(
                &mut children_buf,
                &p_rdf,
                &format!("{p_lr}:hierarchicalSubject"),
                &format!("{p_rdf}:Bag"),
                &hier,
            );
        }
        if let Some(ed) = &self.edit_delta
            && !ed.is_empty()
        {
            let json = serde_json::to_string(ed)?;
            validate_xml_chars("mudroom:EditDelta", &json)?;
            children_buf.push_str("   <");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":EditDelta>");
            children_buf.push_str(&escape_xml_text(&json));
            children_buf.push_str("</");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":EditDelta>\n");
        }
        if !self.variants.is_empty() {
            let json = serde_json::to_string(&self.variants)?;
            validate_xml_chars("mudroom:Variant", &json)?;
            children_buf.push_str("   <");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":Variant>");
            children_buf.push_str(&escape_xml_text(&json));
            children_buf.push_str("</");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":Variant>\n");
        }
        if !self.metadata.typed_tags.is_empty() {
            let json = serde_json::to_string(&self.metadata.typed_tags)?;
            validate_xml_chars("mudroom:TypedTag", &json)?;
            children_buf.push_str("   <");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":TypedTag>");
            children_buf.push_str(&escape_xml_text(&json));
            children_buf.push_str("</");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":TypedTag>\n");
        }
        if !self.metadata.rejected_tags.is_empty() {
            let json = serde_json::to_string(&self.metadata.rejected_tags)?;
            validate_xml_chars("mudroom:RejectedTag", &json)?;
            children_buf.push_str("   <");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":RejectedTag>");
            children_buf.push_str(&escape_xml_text(&json));
            children_buf.push_str("</");
            children_buf.push_str(&p_mr);
            children_buf.push_str(":RejectedTag>\n");
        }
        if let Some((ref p_mwg, ref p_st_area, ref p_st_dim)) = mwg_prefixes {
            write_mwg_regions(
                &mut children_buf,
                (&p_rdf, p_mwg, p_st_area, p_st_dim, &p_mr),
                self.mwg_dimensions,
                &exportable_regions,
            )?;
        }
        for child in &self.foreign_children {
            children_buf.push_str("   ");
            children_buf.push_str(child);
            if !child.ends_with('\n') {
                children_buf.push('\n');
            }
        }

        if children_buf.is_empty() {
            out.push_str("/>\n");
        } else {
            out.push_str(">\n");
            out.push_str(&children_buf);
            out.push_str("  </");
            out.push_str(&p_rdf);
            out.push_str(":Description>\n");
        }

        for desc in &self.foreign_descriptions {
            out.push_str("  ");
            out.push_str(desc);
            if !desc.ends_with('\n') {
                out.push('\n');
            }
        }

        out.push_str(" </");
        out.push_str(&p_rdf);
        out.push_str(":RDF>\n</");
        out.push_str(&p_x);
        out.push_str(":xmpmeta>\n");
        if let Some(end) = &self.xpacket_end {
            out.push_str("<?xpacket ");
            out.push_str(end);
            out.push_str("?>\n");
        }
        Ok(out)
    }

    /// Reads and parses an `.xmp` sidecar file from `path`, enforcing [`DEFAULT_MAX_XMP_BYTES`].
    pub fn read_file(path: &Path) -> Result<Self> {
        let xml = read_limited_string(path, "XMP", DEFAULT_MAX_XMP_BYTES)?;
        Self::parse(&xml)
    }

    /// Atomically writes this `.xmp` sidecar (`temp + fsync + rename`) to `path`.
    pub fn write_file(&self, path: &Path) -> Result<()> {
        let xml = self.to_xml_string()?;
        write_atomic(path, xml.as_bytes())
    }
}

fn is_rdf_element(node: Node<'_, '_>, local: &str) -> bool {
    node.has_tag_name((NS_RDF, local))
        || (node.tag_name().namespace().is_none() && node.tag_name().name() == local)
}

fn collect_namespaces(node: Node<'_, '_>, out: &mut BTreeMap<String, String>) {
    for ns in node.namespaces() {
        if let Some(pfx) = ns.name() {
            if pfx == "xml" {
                continue;
            }
            out.entry(pfx.to_owned())
                .or_insert_with(|| ns.uri().to_owned());
        }
    }
}

fn is_managed_field(ns: Option<&str>, local: &str) -> bool {
    matches!(
        (ns, local),
        (Some(NS_XMP), "Rating" | "Label")
            | (
                Some(NS_DC),
                "title" | "description" | "creator" | "rights" | "subject"
            )
            | (Some(NS_LR), "hierarchicalSubject")
            | (Some(NS_EXIF), "DateTimeOriginal")
            | (Some(NS_TIFF), "Orientation")
            | (
                Some(NS_MUDROOM),
                "Blake3"
                    | "Flag"
                    | "Variant"
                    | "EditDelta"
                    | "LookProfileId"
                    | "TypedTag"
                    | "RejectedTag"
            )
    )
}

fn desc_has_managed_fields(desc: Node<'_, '_>) -> bool {
    desc.attributes()
        .any(|a| is_managed_field(a.namespace(), a.name()))
        || desc
            .children()
            .filter(|n| n.is_element())
            .any(|n| is_managed_field(n.tag_name().namespace(), n.tag_name().name()))
}

fn parse_description(
    xml: &str,
    desc: Node<'_, '_>,
    sidecar: &mut XmpSidecar,
    foreign_attrs: &mut Vec<ForeignAttribute>,
    foreign_children: &mut Vec<String>,
    raw_hierarchical_tags: &mut Vec<String>,
    raw_flat_subjects: &mut Vec<String>,
) -> Result<()> {
    for attr in desc.attributes() {
        let ns = attr.namespace();
        let local = attr.name();
        if (ns == Some(NS_RDF) || ns.is_none()) && local == "about" {
            continue;
        }
        if is_managed_field(ns, local) {
            apply_managed_scalar(
                ns,
                local,
                attr.value(),
                sidecar,
                raw_hierarchical_tags,
                raw_flat_subjects,
            )?;
        } else {
            let prefix = ns
                .and_then(|u| desc.lookup_prefix(u))
                .map(ToOwned::to_owned);
            foreign_attrs.push(ForeignAttribute {
                prefix,
                namespace: ns.map(ToOwned::to_owned),
                local_name: local.to_owned(),
                value: attr.value().to_owned(),
            });
        }
    }

    for child in desc.children() {
        match child.node_type() {
            NodeType::Element => {
                let ns = child.tag_name().namespace();
                let local = child.tag_name().name();
                if ns == Some(NS_MWG_RS) && local == "Regions" {
                    let parsed = parse_mwg_regions(child, sidecar)?;
                    if !parsed {
                        foreign_children.push(xml[child.range()].to_owned());
                    }
                } else if is_managed_field(ns, local) {
                    apply_managed_element(
                        ns,
                        local,
                        child,
                        sidecar,
                        raw_hierarchical_tags,
                        raw_flat_subjects,
                    )?;
                } else {
                    foreign_children.push(xml[child.range()].to_owned());
                }
            }
            NodeType::Comment => {
                foreign_children.push(xml[child.range()].to_owned());
            }
            _ => {}
        }
    }
    Ok(())
}

fn render_secondary_foreign_description(
    desc: Node<'_, '_>,
    inherited_ns: &BTreeMap<String, String>,
    foreign_attrs: &[ForeignAttribute],
    foreign_children: &[String],
) -> String {
    let mut local_ns = BTreeMap::new();
    collect_namespaces(desc, &mut local_ns);
    let mut combined_ns = inherited_ns.clone();
    for (k, v) in &local_ns {
        combined_ns.insert(k.clone(), v.clone());
    }

    let rdf_pfx = desc
        .lookup_prefix(NS_RDF)
        .filter(|p| combined_ns.get(*p).map(String::as_str) == Some(NS_RDF))
        .unwrap_or("rdf")
        .to_owned();

    let mut out = String::new();
    out.push('<');
    out.push_str(&rdf_pfx);
    out.push_str(":Description");

    if let Some(about) = desc
        .attribute((NS_RDF, "about"))
        .or_else(|| desc.attribute("about"))
    {
        out.push(' ');
        out.push_str(&rdf_pfx);
        out.push_str(":about=\"");
        out.push_str(&escape_xml_attr(about));
        out.push('"');
    }

    for (pfx, uri) in &local_ns {
        if inherited_ns.get(pfx).map(String::as_str) != Some(uri.as_str()) {
            out.push_str(" xmlns:");
            out.push_str(pfx);
            out.push_str("=\"");
            out.push_str(&escape_xml_attr(uri));
            out.push('"');
        }
    }

    for attr in foreign_attrs {
        let qname = format_attr_qname(attr, &combined_ns);
        out.push(' ');
        out.push_str(&qname);
        out.push_str("=\"");
        out.push_str(&escape_xml_attr(&attr.value));
        out.push('"');
    }

    if foreign_children.is_empty() {
        out.push_str("/>");
    } else {
        out.push_str(">\n");
        for child in foreign_children {
            out.push_str("   ");
            out.push_str(child);
            if !child.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str("  </");
        out.push_str(&rdf_pfx);
        out.push_str(":Description>");
    }
    out
}

fn allocate_managed_prefix(
    canonical: &str,
    canonical_uri: &str,
    ns_map: &mut BTreeMap<String, String>,
) -> String {
    match ns_map.get(canonical) {
        None => {
            ns_map.insert(canonical.to_owned(), canonical_uri.to_owned());
            canonical.to_owned()
        }
        Some(existing) if existing == canonical_uri => canonical.to_owned(),
        Some(_) => {
            if let Some((existing_pfx, _)) =
                ns_map.iter().find(|(_, u)| u.as_str() == canonical_uri)
            {
                return existing_pfx.clone();
            }
            for i in 1.. {
                let candidate = format!("{canonical}{i}");
                if !ns_map.contains_key(&candidate) {
                    ns_map.insert(candidate.clone(), canonical_uri.to_owned());
                    return candidate;
                }
            }
            unreachable!("unbounded integer prefix search")
        }
    }
}

fn validate_xml_chars(field: &str, s: &str) -> Result<()> {
    for ch in s.chars() {
        let illegal = (ch < ' ' && !matches!(ch, '\t' | '\n' | '\r'))
            || matches!(ch, '\u{FFFE}' | '\u{FFFF}');
        if illegal {
            return Err(CatalogError::invalid_field(
                field,
                format!("contains illegal XML 1.0 character U+{:04X}", ch as u32),
            ));
        }
    }
    Ok(())
}

fn validate_xpacket(field: &str, s: &str) -> Result<()> {
    validate_xml_chars(field, s)?;
    if s.contains("?>") {
        return Err(CatalogError::invalid_field(
            field,
            "processing instruction must not contain '?>'",
        ));
    }
    Ok(())
}

fn apply_managed_scalar(
    ns: Option<&str>,
    local: &str,
    val: &str,
    sidecar: &mut XmpSidecar,
    raw_hierarchical_tags: &mut Vec<String>,
    raw_flat_subjects: &mut Vec<String>,
) -> Result<()> {
    match (ns, local) {
        (Some(NS_XMP), "Rating") => {
            let r: Rating = val.parse().map_err(|_| {
                CatalogError::invalid_field("xmp:Rating", format!("must be in -1..=5, got '{val}'"))
            })?;
            sidecar.metadata.rating = r;
        }
        (Some(NS_XMP), "Label") => {
            if !val.trim().is_empty() {
                sidecar.metadata.color_label = Some(ColorLabel::parse(val)?);
            }
        }
        (Some(NS_DC), "title") => {
            sidecar.metadata.title = Some(val.to_owned());
        }
        (Some(NS_DC), "description") => {
            sidecar.metadata.description = Some(val.to_owned());
        }
        (Some(NS_DC), "rights") => {
            sidecar.metadata.rights = Some(val.to_owned());
        }
        (Some(NS_DC), "creator") => {
            if !val.trim().is_empty() {
                sidecar.metadata.creator = vec![val.to_owned()];
            }
        }
        (Some(NS_DC), "subject") => {
            if !val.trim().is_empty() {
                raw_flat_subjects.push(val.to_owned());
            }
        }
        (Some(NS_LR), "hierarchicalSubject") => {
            if !val.trim().is_empty() {
                raw_hierarchical_tags.push(val.to_owned());
            }
        }
        (Some(NS_EXIF), "DateTimeOriginal") => {
            if !val.trim().is_empty() {
                sidecar.metadata.capture_time = Some(val.to_owned());
            }
        }
        (Some(NS_TIFF), "Orientation") => {
            let o: Orientation = val.parse().map_err(|_| {
                CatalogError::invalid_field(
                    "tiff:Orientation",
                    format!("must be in 1..=8, got '{val}'"),
                )
            })?;
            sidecar.metadata.orientation = Some(o);
        }
        (Some(NS_MUDROOM), "Blake3") => {
            let id = AssetId::from_hex(val.trim()).map_err(|e| {
                CatalogError::invalid_field("mudroom:Blake3", format!("invalid digest: {e}"))
            })?;
            sidecar.asset_id = Some(id);
        }
        (Some(NS_MUDROOM), "Flag") => {
            let flag: Flag = val.parse().map_err(|_| {
                CatalogError::invalid_field("mudroom:Flag", format!("invalid flag '{val}'"))
            })?;
            sidecar.metadata.flag = flag;
        }
        (Some(NS_MUDROOM), "LookProfileId") => {
            if !val.trim().is_empty() {
                sidecar.look_profile_id = Some(val.to_owned());
            }
        }
        (Some(NS_MUDROOM), "EditDelta") => {
            let ed: EditDelta = serde_json::from_str(val).map_err(|e| {
                CatalogError::invalid_field("mudroom:EditDelta", format!("bad JSON: {e}"))
            })?;
            ed.validate()?;
            sidecar.edit_delta = Some(ed);
        }
        (Some(NS_MUDROOM), "Variant") => {
            let vars: Vec<Variant> = serde_json::from_str(val).map_err(|e| {
                CatalogError::invalid_field("mudroom:Variant", format!("bad JSON: {e}"))
            })?;
            for v in &vars {
                v.validate()?;
            }
            sidecar.variants = vars;
        }
        (Some(NS_MUDROOM), "TypedTag") => {
            let tags: BTreeMap<TagKey, TypedTagEntry> = serde_json::from_str(val).map_err(|e| {
                CatalogError::invalid_field("mudroom:TypedTag", format!("bad JSON: {e}"))
            })?;
            for (k, entry) in &tags {
                if k != &entry.key {
                    return Err(CatalogError::invalid_field(
                        "mudroom:TypedTag",
                        format!("map key '{}' mismatches entry key '{}'", k, entry.key),
                    ));
                }
                if matches!(entry.provenance, TagProvenance::Rejected { .. }) {
                    return Err(CatalogError::invalid_field(
                        "mudroom:TypedTag",
                        "active TypedTag cannot carry Rejected provenance",
                    ));
                }
                entry.validate()?;
            }
            sidecar.metadata.typed_tags = tags;
        }
        (Some(NS_MUDROOM), "RejectedTag") => {
            let rejected: BTreeMap<TagKey, TagProvenance> =
                serde_json::from_str(val).map_err(|e| {
                    CatalogError::invalid_field("mudroom:RejectedTag", format!("bad JSON: {e}"))
                })?;
            for prov in rejected.values() {
                if !matches!(prov, TagProvenance::Rejected { .. }) {
                    return Err(CatalogError::invalid_field(
                        "mudroom:RejectedTag",
                        "tombstone must have Rejected provenance",
                    ));
                }
                prov.validate()?;
            }
            sidecar.metadata.rejected_tags = rejected;
        }
        _ => {}
    }
    Ok(())
}

fn apply_managed_element(
    ns: Option<&str>,
    local: &str,
    el: Node<'_, '_>,
    sidecar: &mut XmpSidecar,
    raw_hierarchical_tags: &mut Vec<String>,
    raw_flat_subjects: &mut Vec<String>,
) -> Result<()> {
    match (ns, local) {
        (Some(NS_DC), "title") => {
            sidecar.metadata.title = extract_rdf_alt_or_text(el);
        }
        (Some(NS_DC), "description") => {
            sidecar.metadata.description = extract_rdf_alt_or_text(el);
        }
        (Some(NS_DC), "rights") => {
            sidecar.metadata.rights = extract_rdf_alt_or_text(el);
        }
        (Some(NS_DC), "creator") => {
            let items = extract_rdf_list_or_text(el);
            if !items.is_empty() {
                sidecar.metadata.creator = items;
            }
        }
        (Some(NS_DC), "subject") => {
            raw_flat_subjects.extend(extract_rdf_list_or_text(el));
        }
        (Some(NS_LR), "hierarchicalSubject") => {
            raw_hierarchical_tags.extend(extract_rdf_list_or_text(el));
        }
        _ => {
            let text = collect_element_text(el);
            apply_managed_scalar(
                ns,
                local,
                &text,
                sidecar,
                raw_hierarchical_tags,
                raw_flat_subjects,
            )?;
        }
    }
    Ok(())
}

fn collect_element_text(el: Node<'_, '_>) -> String {
    el.children()
        .filter(|c| c.is_text())
        .filter_map(|c| c.text())
        .collect::<String>()
}

fn extract_rdf_alt_or_text(el: Node<'_, '_>) -> Option<String> {
    if let Some(container) = el.children().find(|n| {
        n.is_element()
            && (is_rdf_element(*n, "Alt") || is_rdf_element(*n, "Bag") || is_rdf_element(*n, "Seq"))
    }) {
        let mut lis = container
            .children()
            .filter(|n| n.is_element() && is_rdf_element(*n, "li"));
        let mut first: Option<String> = None;
        for li in &mut lis {
            let text = collect_element_text(li);
            let lang = li
                .attribute((NS_XML, "lang"))
                .or_else(|| li.attribute("lang"));
            if lang == Some("x-default") {
                return Some(text);
            }
            if first.is_none() {
                first = Some(text);
            }
        }
        first
    } else {
        let text = collect_element_text(el);
        (!text.is_empty()).then_some(text)
    }
}

fn extract_rdf_list_or_text(el: Node<'_, '_>) -> Vec<String> {
    if let Some(container) = el.children().find(|n| {
        n.is_element()
            && (is_rdf_element(*n, "Bag") || is_rdf_element(*n, "Seq") || is_rdf_element(*n, "Alt"))
    }) {
        container
            .children()
            .filter(|n| n.is_element() && is_rdf_element(*n, "li"))
            .map(collect_element_text)
            .filter(|s| !s.trim().is_empty())
            .collect()
    } else {
        let text = collect_element_text(el);
        if text.trim().is_empty() {
            Vec::new()
        } else {
            vec![text]
        }
    }
}

fn reconcile_tags(
    hierarchical: &[String],
    flat: &[String],
    out: &mut BTreeSet<TagPath>,
) -> Result<()> {
    for raw in hierarchical {
        out.insert(TagPath::parse(raw)?);
    }
    let covered_leaves: BTreeSet<String> = out.iter().map(|t| t.leaf().to_owned()).collect();
    for raw in flat {
        let tag = TagPath::parse(raw)?;
        if !out.contains(&tag) && !covered_leaves.contains(tag.as_str()) {
            out.insert(tag);
        }
    }
    Ok(())
}

fn format_attr_qname(attr: &ForeignAttribute, ns_map: &BTreeMap<String, String>) -> String {
    if attr.namespace.as_deref() == Some(NS_XML) {
        return format!("xml:{}", attr.local_name);
    }
    if let Some(pfx) = &attr.prefix
        && ns_map.get(pfx).map(String::as_str) == attr.namespace.as_deref()
    {
        return format!("{pfx}:{}", attr.local_name);
    }
    if let Some(uri) = &attr.namespace
        && let Some((pfx, _)) = ns_map.iter().find(|(_, u)| *u == uri)
    {
        return format!("{pfx}:{}", attr.local_name);
    }
    match &attr.prefix {
        Some(pfx) => format!("{pfx}:{}", attr.local_name),
        None => attr.local_name.clone(),
    }
}

fn write_lang_alt(buf: &mut String, p_rdf: &str, tag: &str, value: &str) {
    buf.push_str("   <");
    buf.push_str(tag);
    buf.push_str(">\n    <");
    buf.push_str(p_rdf);
    buf.push_str(":Alt>\n     <");
    buf.push_str(p_rdf);
    buf.push_str(":li xml:lang=\"x-default\">");
    buf.push_str(&escape_xml_text(value));
    buf.push_str("</");
    buf.push_str(p_rdf);
    buf.push_str(":li>\n    </");
    buf.push_str(p_rdf);
    buf.push_str(":Alt>\n   </");
    buf.push_str(tag);
    buf.push_str(">\n");
}

fn write_rdf_list(buf: &mut String, p_rdf: &str, tag: &str, container: &str, items: &[String]) {
    buf.push_str("   <");
    buf.push_str(tag);
    buf.push_str(">\n    <");
    buf.push_str(container);
    buf.push_str(">\n");
    for item in items {
        buf.push_str("     <");
        buf.push_str(p_rdf);
        buf.push_str(":li>");
        buf.push_str(&escape_xml_text(item));
        buf.push_str("</");
        buf.push_str(p_rdf);
        buf.push_str(":li>\n");
    }
    buf.push_str("    </");
    buf.push_str(container);
    buf.push_str(">\n   </");
    buf.push_str(tag);
    buf.push_str(">\n");
}

/// Escapes special XML characters for element text content (`&`, `<`, `>`, `\r`).
pub fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
    out
}

/// Escapes special XML characters for attribute values (`&`, `<`, `>`, `"`, `'`, `\t`, `\n`, `\r`).
pub fn escape_xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
    out
}

fn is_exportable_mwg_region(region: &FaceRegion) -> bool {
    if matches!(region.provenance, TagProvenance::Rejected { .. }) {
        return false;
    }
    match &region.subject {
        RegionSubject::Cluster(_) => false,
        RegionSubject::Named(_) => matches!(region.provenance, TagProvenance::Human { .. }),
        RegionSubject::Unassigned => {
            !matches!(region.kind, RegionKind::Face)
                || matches!(region.provenance, TagProvenance::Human { .. })
        }
    }
}

fn write_mwg_regions(
    buf: &mut String,
    (p_rdf, p_mwg, p_area, p_dim, p_mr): (&str, &str, &str, &str, &str),
    dims: Option<(u32, u32)>,
    regions: &[&FaceRegion],
) -> Result<()> {
    buf.push_str(&format!(
        "   <{p_mwg}:Regions {p_rdf}:parseType=\"Resource\">\n"
    ));
    if let Some((w, h)) = dims {
        buf.push_str(&format!(
            "    <{p_mwg}:AppliedToDimensions {p_dim}:w=\"{w}\" {p_dim}:h=\"{h}\" {p_dim}:unit=\"pixel\"/>\n"
        ));
    }
    buf.push_str(&format!("    <{p_mwg}:RegionList>\n     <{p_rdf}:Bag>\n"));
    for reg in regions {
        let (cx, cy, rw, rh) = reg.rect.to_mwg_area();
        let rtype = reg.kind.as_mwg_str();
        validate_xml_chars("mwg-rs:Type", rtype)?;
        let name_opt = reg.display_name.as_deref().or_else(|| match &reg.subject {
            RegionSubject::Named(pid) => Some(pid.as_str()),
            _ => None,
        });
        buf.push_str(&format!(
            "      <{p_rdf}:li {p_rdf}:parseType=\"Resource\">\n"
        ));
        buf.push_str(&format!(
            "       <{p_mwg}:Area {p_area}:x=\"{cx:.6}\" {p_area}:y=\"{cy:.6}\" {p_area}:w=\"{rw:.6}\" {p_area}:h=\"{rh:.6}\" {p_area}:unit=\"normalized\"/>\n"
        ));
        buf.push_str(&format!(
            "       <{p_mwg}:Type>{}</{p_mwg}:Type>\n",
            escape_xml_text(rtype)
        ));
        if let Some(name) = name_opt {
            validate_xml_chars("mwg-rs:Name", name)?;
            buf.push_str(&format!(
                "       <{p_mwg}:Name>{}</{p_mwg}:Name>\n",
                escape_xml_text(name)
            ));
        }
        buf.push_str(&format!(
            "       <{p_mr}:RegionId>{}</{p_mr}:RegionId>\n",
            escape_xml_text(reg.id.as_str())
        ));
        if let RegionSubject::Named(ref pid) = reg.subject {
            buf.push_str(&format!(
                "       <{p_mr}:PersonId>{}</{p_mr}:PersonId>\n",
                escape_xml_text(pid.as_str())
            ));
        }
        let prov_json = serde_json::to_string(&reg.provenance)?;
        validate_xml_chars("mudroom:Provenance", &prov_json)?;
        buf.push_str(&format!(
            "       <{p_mr}:Provenance>{}</{p_mr}:Provenance>\n",
            escape_xml_text(&prov_json)
        ));
        buf.push_str(&format!("      </{p_rdf}:li>\n"));
    }
    buf.push_str(&format!(
        "     </{p_rdf}:Bag>\n    </{p_mwg}:RegionList>\n   </{p_mwg}:Regions>\n"
    ));
    Ok(())
}

fn mwg_attr_or_child<'a>(node: Node<'a, '_>, ns: &str, local: &str) -> Option<String> {
    if let Some(v) = node.attribute((ns, local)) {
        return Some(v.to_owned());
    }
    if let Some(v) = node.attribute(local) {
        return Some(v.to_owned());
    }
    node.children()
        .find(|n| {
            n.is_element()
                && (n.has_tag_name((ns, local))
                    || (n.tag_name().namespace().is_none() && n.tag_name().name() == local))
        })
        .map(collect_element_text)
        .filter(|s| !s.is_empty())
}

fn parse_mwg_regions(regions_el: Node<'_, '_>, sidecar: &mut XmpSidecar) -> Result<bool> {
    let regions_root = regions_el
        .children()
        .find(|n| n.is_element() && is_rdf_element(*n, "Description"))
        .unwrap_or(regions_el);
    let dims_el = regions_root.children().find(|n| {
        n.is_element()
            && (n.has_tag_name((NS_MWG_RS, "AppliedToDimensions"))
                || n.tag_name().name() == "AppliedToDimensions")
    });
    if let Some(d_el) = dims_el
        && let (Some(ws), Some(hs)) = (
            mwg_attr_or_child(d_el, NS_STDIM, "w"),
            mwg_attr_or_child(d_el, NS_STDIM, "h"),
        )
        && let (Ok(w), Ok(h)) = (ws.trim().parse::<u32>(), hs.trim().parse::<u32>())
        && w > 0
        && h > 0
    {
        sidecar.mwg_dimensions = Some((w, h));
    }

    let Some(list_el) = regions_root.children().find(|n| {
        n.is_element()
            && (n.has_tag_name((NS_MWG_RS, "RegionList")) || n.tag_name().name() == "RegionList")
    }) else {
        return Ok(false);
    };

    let bag_el = list_el
        .children()
        .find(|n| n.is_element() && (is_rdf_element(*n, "Bag") || is_rdf_element(*n, "Seq")))
        .unwrap_or(list_el);

    let lis: Vec<Node<'_, '_>> = bag_el
        .children()
        .filter(|n| n.is_element() && is_rdf_element(*n, "li"))
        .collect();
    if lis.is_empty() {
        return Ok(false);
    }

    let mut out_regions = Vec::new();
    for (idx, li) in lis.into_iter().enumerate() {
        let li_node = li
            .children()
            .find(|n| n.is_element() && is_rdf_element(*n, "Description"))
            .unwrap_or(li);
        let area_el = li_node.children().find(|n| {
            n.is_element() && (n.has_tag_name((NS_MWG_RS, "Area")) || n.tag_name().name() == "Area")
        });
        let Some(a_el) = area_el else {
            continue;
        };
        let mut cx: f32 = mwg_attr_or_child(a_el, NS_STAREA, "x")
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| CatalogError::InvalidXmp("mwg-rs:Area missing stArea:x".into()))?;
        let mut cy: f32 = mwg_attr_or_child(a_el, NS_STAREA, "y")
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| CatalogError::InvalidXmp("mwg-rs:Area missing stArea:y".into()))?;
        let mut rw: f32 = mwg_attr_or_child(a_el, NS_STAREA, "w")
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| CatalogError::InvalidXmp("mwg-rs:Area missing stArea:w".into()))?;
        let mut rh: f32 = mwg_attr_or_child(a_el, NS_STAREA, "h")
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| CatalogError::InvalidXmp("mwg-rs:Area missing stArea:h".into()))?;
        if let Some(unit) = mwg_attr_or_child(a_el, NS_STAREA, "unit")
            && unit.trim().eq_ignore_ascii_case("pixel")
            && let Some((dim_w, dim_h)) = sidecar.mwg_dimensions
            && dim_w > 0
            && dim_h > 0
        {
            cx /= dim_w as f32;
            rw /= dim_w as f32;
            cy /= dim_h as f32;
            rh /= dim_h as f32;
        }
        let rect = RegionRect::from_mwg_area(cx, cy, rw, rh)?;

        let rtype_raw =
            mwg_attr_or_child(li_node, NS_MWG_RS, "Type").unwrap_or_else(|| "Face".into());
        let kind = RegionKind::from_mwg_str(&rtype_raw);
        let name_opt = mwg_attr_or_child(li_node, NS_MWG_RS, "Name")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let region_id = match mwg_attr_or_child(li_node, NS_MUDROOM, "RegionId") {
            Some(rid) => RegionId::parse(&rid)?,
            None => RegionId::parse(&format!("r_xmp_{idx}"))?,
        };
        let person_id = match mwg_attr_or_child(li_node, NS_MUDROOM, "PersonId") {
            Some(pid) => Some(PersonId::parse(&pid)?),
            None => name_opt.as_deref().map(PersonId::from_seed),
        };
        let subject = match person_id {
            Some(pid) => RegionSubject::Named(pid),
            None => RegionSubject::Unassigned,
        };
        let provenance = match mwg_attr_or_child(li_node, NS_MUDROOM, "Provenance") {
            Some(p_json) => serde_json::from_str(&p_json).map_err(|e| {
                CatalogError::invalid_field("mudroom:Provenance", format!("bad JSON: {e}"))
            })?,
            None => TagProvenance::Human {
                actor_id: ActorId::parse("xmp_import")?,
            },
        };
        let reg = FaceRegion {
            id: region_id,
            rect,
            kind,
            subject,
            display_name: name_opt,
            provenance,
            detector_landmarks: None,
        };
        reg.validate()?;
        out_regions.push(reg);
    }

    sidecar.metadata.face_regions = out_regions;
    Ok(true)
}
