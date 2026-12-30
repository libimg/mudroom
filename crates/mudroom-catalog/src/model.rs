use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, ops,
    str::FromStr,
};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use serde::{Deserialize, Serialize};

use crate::error::{CatalogError, Result};

fn check_clean_text(field: &str, s: &str, max_bytes: usize) -> Result<()> {
    if s.is_empty() {
        return Err(CatalogError::invalid_field(field, "must not be empty"));
    }
    if s.len() > max_bytes {
        return Err(CatalogError::invalid_field(
            field,
            format!("exceeds {max_bytes} bytes"),
        ));
    }
    if s.chars().any(char::is_control) {
        return Err(CatalogError::invalid_field(
            field,
            "control characters are forbidden",
        ));
    }
    Ok(())
}

fn check_finite(field: &str, v: f64) -> Result<()> {
    if !v.is_finite() {
        return Err(CatalogError::invalid_field(
            field,
            "must be a finite number",
        ));
    }
    Ok(())
}

macro_rules! validated_str_newtype {
    ($ty:ident, $parse:path) => {
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl FromStr for $ty {
            type Err = CatalogError;
            fn from_str(s: &str) -> Result<Self> {
                $parse(s)
            }
        }
        impl TryFrom<String> for $ty {
            type Error = CatalogError;
            fn try_from(s: String) -> Result<Self> {
                $parse(&s)
            }
        }
        impl From<$ty> for String {
            fn from(v: $ty) -> Self {
                v.0
            }
        }
    };
}

/// Ordered, validated wrapper around [`AssetId`] suitable for `BTreeMap` keys and sorted sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AssetKey(pub AssetId);

impl AssetKey {
    /// Parses a 64-char lowercase/uppercase hex `blake3` digest into an [`AssetKey`].
    pub fn from_hex(s: &str) -> Result<Self> {
        AssetId::from_hex(s)
            .map(Self)
            .map_err(|e| CatalogError::invalid_field("asset_id", e.to_string()))
    }

    /// Returns the underlying [`AssetId`].
    pub const fn as_asset_id(self) -> AssetId {
        self.0
    }
}

impl Ord for AssetKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.0.as_bytes().cmp(other.0.0.as_bytes())
    }
}

impl PartialOrd for AssetKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl ops::Deref for AssetKey {
    type Target = AssetId;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<AssetId> for AssetKey {
    fn from(id: AssetId) -> Self {
        Self(id)
    }
}

impl From<AssetKey> for AssetId {
    fn from(key: AssetKey) -> Self {
        key.0
    }
}

impl fmt::Display for AssetKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for AssetKey {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        Self::from_hex(s)
    }
}

impl TryFrom<String> for AssetKey {
    type Error = CatalogError;
    fn try_from(s: String) -> Result<Self> {
        Self::from_hex(&s)
    }
}

impl From<AssetKey> for String {
    fn from(k: AssetKey) -> Self {
        k.0.to_hex()
    }
}

/// XMP star rating in `-1..=5` (`-1` = rejected, `0` = unrated, `1..=5` = stars).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(try_from = "i8", into = "i8")]
pub struct Rating(i8);

impl Rating {
    /// Unrated (`0`).
    pub const UNRATED: Self = Self(0);
    /// Rejected (`-1`).
    pub const REJECTED: Self = Self(-1);

    /// Validates a star rating in `-1..=5`.
    pub fn new(value: i8) -> Result<Self> {
        if !(-1..=5).contains(&value) {
            return Err(CatalogError::invalid_field(
                "rating",
                format!("must be in -1..=5, got {value}"),
            ));
        }
        Ok(Self(value))
    }

    /// Returns the integer rating value (`-1..=5`).
    pub const fn as_i8(self) -> i8 {
        self.0
    }
}

impl fmt::Display for Rating {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Rating {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        let v: i8 = s
            .trim()
            .parse()
            .map_err(|_| CatalogError::invalid_field("rating", format!("bad integer '{s}'")))?;
        Self::new(v)
    }
}

impl TryFrom<i8> for Rating {
    type Error = CatalogError;
    fn try_from(value: i8) -> Result<Self> {
        Self::new(value)
    }
}

impl From<Rating> for i8 {
    fn from(r: Rating) -> Self {
        r.0
    }
}

/// Culling pick/reject flag (`none`, `pick`, `reject`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Flag {
    /// Unflagged.
    #[default]
    None,
    /// Picked / flagged for keep.
    Pick,
    /// Rejected / flagged for discard.
    Reject,
}

impl Flag {
    /// Canonical lowercase representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pick => "pick",
            Self::Reject => "reject",
        }
    }
}

impl fmt::Display for Flag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Flag {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "unflagged" | "0" => Ok(Self::None),
            "pick" | "picked" | "1" => Ok(Self::Pick),
            "reject" | "rejected" | "-1" => Ok(Self::Reject),
            _ => Err(CatalogError::invalid_field(
                "flag",
                format!("expected none|pick|reject, got '{s}'"),
            )),
        }
    }
}

/// EXIF/TIFF orientation tag in `1..=8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Orientation(u8);

impl Orientation {
    /// Normal top-left orientation (`1`).
    pub const NORMAL: Self = Self(1);

    /// Validates a TIFF orientation code in `1..=8`.
    pub fn new(value: u8) -> Result<Self> {
        if !(1..=8).contains(&value) {
            return Err(CatalogError::invalid_field(
                "orientation",
                format!("must be in 1..=8, got {value}"),
            ));
        }
        Ok(Self(value))
    }

    /// Returns the integer orientation value (`1..=8`).
    pub const fn as_u8(self) -> u8 {
        self.0
    }
}

impl fmt::Display for Orientation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Orientation {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        let v: u8 = s.trim().parse().map_err(|_| {
            CatalogError::invalid_field("orientation", format!("bad integer '{s}'"))
        })?;
        Self::new(v)
    }
}

impl TryFrom<u8> for Orientation {
    type Error = CatalogError;
    fn try_from(value: u8) -> Result<Self> {
        Self::new(value)
    }
}

impl From<Orientation> for u8 {
    fn from(o: Orientation) -> Self {
        o.0
    }
}

/// Non-empty, control-character-free color label string (`xmp:Label`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ColorLabel(String);

impl ColorLabel {
    /// Validates and constructs a color label.
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        check_clean_text("color_label", trimmed, 128)?;
        Ok(Self(trimmed.to_owned()))
    }

    /// Returns the label text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns a normalized lowercase key for cross-app label matching.
    pub fn canonical_key(&self) -> String {
        self.0.to_ascii_lowercase()
    }
}
validated_str_newtype!(ColorLabel, ColorLabel::parse);

/// Actor identifier for HLC timestamps and sharded `events/<actor_id>.ndjson` streams.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ActorId(String);

impl ActorId {
    /// Validates a filesystem-safe actor identifier (`[A-Za-z0-9._-]`, `1..=128` bytes, no `..`).
    pub fn parse(input: &str) -> Result<Self> {
        if input.is_empty() || input.len() > 128 {
            return Err(CatalogError::invalid_field(
                "actor_id",
                "must be 1..=128 bytes",
            ));
        }
        if matches!(input, "." | "..") || input.contains("..") {
            return Err(CatalogError::invalid_field(
                "actor_id",
                "must not contain '..'",
            ));
        }
        if !input
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(CatalogError::invalid_field(
                "actor_id",
                "must contain only [A-Za-z0-9._-]",
            ));
        }
        Ok(Self(input.to_owned()))
    }

    /// Returns the actor identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(ActorId, ActorId::parse);

/// Identifier for an asset edit variant (`"master"` or a virtual copy ID).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct VariantId(String);

impl VariantId {
    /// Default primary variant identifier (`"master"`).
    pub fn master() -> Self {
        Self("master".to_owned())
    }

    /// Validates a variant identifier (`1..=128` bytes, no slashes or control chars).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        check_clean_text("variant_id", trimmed, 128)?;
        if trimmed.contains(['/', '\\']) {
            return Err(CatalogError::invalid_field(
                "variant_id",
                "must not contain slashes",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Returns the variant identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(VariantId, VariantId::parse);

/// Identifier for a hierarchical collection or collection container.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CollectionId(String);

impl CollectionId {
    /// Validates a collection identifier (`1..=128` bytes, no slashes or control chars).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        check_clean_text("collection_id", trimmed, 128)?;
        if trimmed.contains(['/', '\\']) {
            return Err(CatalogError::invalid_field(
                "collection_id",
                "must not contain slashes",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Returns the collection identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(CollectionId, CollectionId::parse);

/// Canonical pipe-delimited hierarchical tag (`A|B|C`, synced with `lr:hierarchicalSubject`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TagPath(String);

impl TagPath {
    /// Parses and normalizes a pipe-delimited tag path (`"Place|Japan|Kyoto"`).
    pub fn parse(input: &str) -> Result<Self> {
        check_clean_text("tag", input, 512)?;
        let mut norm = Vec::new();
        for seg in input.split('|') {
            let trimmed = seg.trim();
            if trimmed.is_empty() {
                return Err(CatalogError::invalid_field(
                    "tag",
                    format!("empty hierarchy segment in '{input}'"),
                ));
            }
            norm.push(trimmed);
        }
        Ok(Self(norm.join("|")))
    }

    /// Converts a slash-delimited hierarchy (e.g., `digiKam:TagsList` `"Place/Japan/Kyoto"`) to `A|B|C`.
    pub fn from_slash_hierarchy(input: &str) -> Result<Self> {
        check_clean_text("tag", input, 512)?;
        if input.contains('|') {
            return Err(CatalogError::invalid_field(
                "tag",
                format!("literal '|' is forbidden in slash hierarchy '{input}'"),
            ));
        }
        let trimmed = input.trim().trim_matches('/');
        if trimmed.is_empty() {
            return Err(CatalogError::invalid_field("tag", "empty slash hierarchy"));
        }
        let mut norm = Vec::new();
        for seg in trimmed.split('/') {
            let s = seg.trim();
            if s.is_empty() {
                return Err(CatalogError::invalid_field(
                    "tag",
                    format!("empty hierarchy segment in '{input}'"),
                ));
            }
            norm.push(s);
        }
        Ok(Self(norm.join("|")))
    }

    /// Returns the canonical `A|B|C` representation.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Converts `A|B|C` to slash-delimited `A/B/C`.
    pub fn to_slash_hierarchy(&self) -> String {
        self.segments().collect::<Vec<_>>().join("/")
    }

    /// Iterates hierarchy segments from root to leaf.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('|')
    }

    /// Returns the leaf keyword (e.g. `"Kyoto"` for `"Place|Japan|Kyoto"`).
    pub fn leaf(&self) -> &str {
        self.0.rsplit_once('|').map_or(&self.0, |(_, leaf)| leaf)
    }

    /// Returns the parent hierarchy if this tag has depth > 1.
    pub fn parent(&self) -> Option<Self> {
        self.0.rsplit_once('|').map(|(p, _)| Self(p.to_owned()))
    }

    /// Returns all ancestor paths from root down to `parent()`.
    pub fn ancestors(&self) -> Vec<Self> {
        let mut out = Vec::new();
        let mut cur = self.parent();
        while let Some(p) = cur {
            cur = p.parent();
            out.push(p);
        }
        out.reverse();
        out
    }

    /// Returns `true` if `self` equals `ancestor` or lies strictly underneath it.
    pub fn is_in_subtree(&self, ancestor: &Self) -> bool {
        self.0 == ancestor.0
            || self
                .0
                .strip_prefix(&ancestor.0)
                .is_some_and(|rest| rest.starts_with('|'))
    }
}
validated_str_newtype!(TagPath, TagPath::parse);

/// Grouping kind for linked asset companions.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum PairKind {
    /// Camera `RAW + JPEG` pair sharing shutter event.
    #[default]
    RawJpeg,
    /// Continuous burst sequence.
    Burst,
    /// Exposure / focus bracket stack.
    Bracket,
    /// Still + companion motion clip (e.g. Live Photo).
    LivePhoto,
}

/// Companion-grouping key linking `RAW + JPEG` or burst frames while preserving per-file `blake3` IDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PairKey {
    /// Relationship kind.
    pub kind: PairKind,
    /// Shared file stem (without extension).
    pub stem: String,
    /// Capture timestamp (ISO-8601 / EXIF string) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<String>,
    /// Camera body serial number when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_serial: Option<String>,
    /// Optional burst/stack group identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

impl PairKey {
    /// Validates pair-key fields.
    pub fn validate(&self) -> Result<()> {
        check_clean_text("pair_key.stem", &self.stem, 256)?;
        if let Some(ct) = &self.capture_time {
            check_clean_text("pair_key.capture_time", ct, 128)?;
        }
        if let Some(serial) = &self.camera_serial {
            check_clean_text("pair_key.camera_serial", serial, 128)?;
        }
        if let Some(gid) = &self.group_id {
            check_clean_text("pair_key.group_id", gid, 128)?;
        }
        Ok(())
    }
}

/// Unique key identifying a physical replica binding `(endpoint_uri, rel_path)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LocationKey {
    /// Storage endpoint (`file:///...`, `smb://...`, `s3://...`, etc.).
    pub endpoint_uri: EndpointUri,
    /// Traversal-jailed relative path under `endpoint_uri`.
    pub rel_path: RelPath,
}

/// Physical storage binding decoupled from content-addressed [`AssetId`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationBinding {
    /// Storage endpoint URI.
    pub endpoint_uri: EndpointUri,
    /// Traversal-jailed relative path under `endpoint_uri`.
    pub rel_path: RelPath,
    /// Whether the bytes are currently observed present at this binding.
    pub present: bool,
    /// Optional observed byte length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    /// Optional observed modification timestamp (Unix nanoseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    /// Optional associated `.xmp` sidecar relative path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_path: Option<RelPath>,
    /// Optional last observed `blake3` of the sidecar for 3-way conflict detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_blake3: Option<AssetId>,
}

impl LocationBinding {
    /// Returns the canonical [`LocationKey`] for this binding.
    pub fn key(&self) -> LocationKey {
        LocationKey {
            endpoint_uri: self.endpoint_uri.clone(),
            rel_path: self.rel_path.clone(),
        }
    }
}

/// Validated WGS-84 GPS coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GpsCoords {
    /// Decimal latitude in `-90.0..=90.0`.
    pub latitude: f64,
    /// Decimal longitude in `-180.0..=180.0`.
    pub longitude: f64,
    /// Optional altitude in meters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altitude_m: Option<f64>,
}

impl GpsCoords {
    /// Validates finiteness and geographic bounds.
    pub fn validate(&self) -> Result<()> {
        check_finite("gps.latitude", self.latitude)?;
        check_finite("gps.longitude", self.longitude)?;
        if !(-90.0..=90.0).contains(&self.latitude) {
            return Err(CatalogError::invalid_field(
                "gps.latitude",
                "must be in -90.0..=90.0",
            ));
        }
        if !(-180.0..=180.0).contains(&self.longitude) {
            return Err(CatalogError::invalid_field(
                "gps.longitude",
                "must be in -180.0..=180.0",
            ));
        }
        if let Some(alt) = self.altitude_m {
            check_finite("gps.altitude_m", alt)?;
        }
        Ok(())
    }
}

/// Normalized `[0.0, 1.0]` editorial crop rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropRect {
    /// Normalized top edge (`0.0..bottom`).
    pub top: f64,
    /// Normalized left edge (`0.0..right`).
    pub left: f64,
    /// Normalized bottom edge (`top..=1.0`).
    pub bottom: f64,
    /// Normalized right edge (`left..=1.0`).
    pub right: f64,
    /// Crop rotation angle in degrees.
    #[serde(default)]
    pub angle_deg: f64,
}

impl CropRect {
    /// Validates finite normalized bounds (`0 <= top < bottom <= 1`, `0 <= left < right <= 1`).
    pub fn validate(&self) -> Result<()> {
        for (name, val) in [
            ("crop.top", self.top),
            ("crop.left", self.left),
            ("crop.bottom", self.bottom),
            ("crop.right", self.right),
            ("crop.angle_deg", self.angle_deg),
        ] {
            check_finite(name, val)?;
        }
        if !(0.0..=1.0).contains(&self.top)
            || !(0.0..=1.0).contains(&self.left)
            || !(0.0..=1.0).contains(&self.bottom)
            || !(0.0..=1.0).contains(&self.right)
        {
            return Err(CatalogError::invalid_field(
                "crop",
                "coordinates must be in 0.0..=1.0",
            ));
        }
        if self.top >= self.bottom || self.left >= self.right {
            return Err(CatalogError::invalid_field(
                "crop",
                "requires top < bottom and left < right",
            ));
        }
        Ok(())
    }
}

/// Single control point on a parametric 1D tone curve.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CurvePoint {
    /// Input coordinate (typically `0.0..=1.0` or `0.0..=255.0`).
    pub x: f64,
    /// Output coordinate.
    pub y: f64,
}

impl CurvePoint {
    /// Validates finite coordinates.
    pub fn validate(&self) -> Result<()> {
        check_finite("tone_curve.x", self.x)?;
        check_finite("tone_curve.y", self.y)?;
        Ok(())
    }
}

/// Canonical parametric edit recipe stored per [`Variant`] (`mudroom:EditDelta`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditDelta {
    /// Exposure compensation in EV stops.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ev_delta: Option<f64>,
    /// White balance temperature in Kelvin (or relative delta when negative/mode-specific).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wb_temp_k: Option<f64>,
    /// White balance green-magenta tint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wb_tint: Option<f64>,
    /// Midtone contrast adjustment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contrast: Option<f64>,
    /// Highlight recovery / boost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highlights: Option<f64>,
    /// Shadow lift / deepen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadows: Option<f64>,
    /// White point adjustment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whites: Option<f64>,
    /// Black point lift / crush.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blacks: Option<f64>,
    /// Local micro-contrast / clarity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clarity: Option<f64>,
    /// Selective saturation boost for muted colors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vibrance: Option<f64>,
    /// Global saturation adjustment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saturation: Option<f64>,
    /// Editorial crop rectangle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crop: Option<CropRect>,
    /// Straightening rotation in degrees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotation_deg: Option<f64>,
    /// Parametric tone curve control points.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tone_curve: Vec<CurvePoint>,
    /// Forward-compatible named extra parameters.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl EditDelta {
    /// Returns `true` if no edit parameters are set.
    pub fn is_empty(&self) -> bool {
        self.ev_delta.is_none()
            && self.wb_temp_k.is_none()
            && self.wb_tint.is_none()
            && self.contrast.is_none()
            && self.highlights.is_none()
            && self.shadows.is_none()
            && self.whites.is_none()
            && self.blacks.is_none()
            && self.clarity.is_none()
            && self.vibrance.is_none()
            && self.saturation.is_none()
            && self.crop.is_none()
            && self.rotation_deg.is_none()
            && self.tone_curve.is_empty()
            && self.extra.is_empty()
    }

    /// Validates all numeric fields for finiteness and crop geometry bounds.
    pub fn validate(&self) -> Result<()> {
        for (name, val) in [
            ("edit_delta.ev_delta", self.ev_delta),
            ("edit_delta.wb_temp_k", self.wb_temp_k),
            ("edit_delta.wb_tint", self.wb_tint),
            ("edit_delta.contrast", self.contrast),
            ("edit_delta.highlights", self.highlights),
            ("edit_delta.shadows", self.shadows),
            ("edit_delta.whites", self.whites),
            ("edit_delta.blacks", self.blacks),
            ("edit_delta.clarity", self.clarity),
            ("edit_delta.vibrance", self.vibrance),
            ("edit_delta.saturation", self.saturation),
            ("edit_delta.rotation_deg", self.rotation_deg),
        ] {
            if let Some(v) = val {
                check_finite(name, v)?;
            }
        }
        if let Some(crop) = &self.crop {
            crop.validate()?;
        }
        for pt in &self.tone_curve {
            pt.validate()?;
        }
        Ok(())
    }
}

/// Non-destructive edit variant (master or virtual copy) sharing one underlying `blake3` asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Variant {
    /// Variant identifier (e.g. `"master"` or `"vc-bw"`).
    pub id: VariantId,
    /// Optional human-readable virtual copy label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether this is the primary/master variant for the asset.
    #[serde(default)]
    pub is_master: bool,
    /// Optional `LookProfile` identifier applied before `edit_delta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look_profile_id: Option<String>,
    /// Parametric edit recipe.
    #[serde(default)]
    pub edit_delta: EditDelta,
    /// Verbatim foreign-namespace adjustment payloads keyed by namespace/tool (e.g. `"crs"`, `"darktable"`, `"cos"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub foreign_passthrough: BTreeMap<String, String>,
}

impl Variant {
    /// Creates a new default master variant.
    pub fn master() -> Self {
        Self {
            id: VariantId::master(),
            name: None,
            is_master: true,
            look_profile_id: None,
            edit_delta: EditDelta::default(),
            foreign_passthrough: BTreeMap::new(),
        }
    }

    /// Validates variant fields, passthrough namespace keys, and nested `EditDelta`.
    pub fn validate(&self) -> Result<()> {
        if let Some(name) = &self.name {
            check_clean_text("variant.name", name, 256)?;
        }
        if let Some(lp) = &self.look_profile_id {
            check_clean_text("variant.look_profile_id", lp, 256)?;
        }
        for ns in self.foreign_passthrough.keys() {
            check_clean_text("variant.foreign_passthrough.namespace", ns, 128)?;
        }
        self.edit_delta.validate()
    }
}

/// Stable reference to a specific `(asset_id, variant_id)` in a collection.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VariantRef {
    /// Content-addressed asset ID.
    pub asset_id: AssetId,
    /// Target variant ID on that asset.
    pub variant_id: VariantId,
}

impl VariantRef {
    /// Creates a reference targeting an asset's master variant.
    pub fn master(asset_id: AssetId) -> Self {
        Self {
            asset_id,
            variant_id: VariantId::master(),
        }
    }
}

impl Ord for VariantRef {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.asset_id
            .0
            .as_bytes()
            .cmp(other.asset_id.0.as_bytes())
            .then_with(|| self.variant_id.cmp(&other.variant_id))
    }
}

impl PartialOrd for VariantRef {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// IPTC Core location, attribution, and workflow fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IptcCore {
    /// City (`photoshop:City`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    /// State or province (`photoshop:State`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Country (`photoshop:Country`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// ISO country code (`Iptc4xmpCore:CountryCode`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_code: Option<String>,
    /// Credit line (`photoshop:Credit`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit: Option<String>,
    /// Source (`photoshop:Source`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Headline (`photoshop:Headline`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headline: Option<String>,
    /// Special instructions (`photoshop:Instructions`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Copyright status (`xmpRights:Marked`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rights_marked: Option<bool>,
}

/// Canonical MWG/IPTC/XMP asset metadata independent of physical location.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssetMetadata {
    /// Star rating (`-1..=5`).
    pub rating: Rating,
    /// Pick / reject culling flag.
    pub flag: Flag,
    /// Color label (`xmp:Label`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_label: Option<ColorLabel>,
    /// Asset title (`dc:title`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Caption / description (`dc:description`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Creators / photographers (`dc:creator`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub creator: Vec<String>,
    /// Copyright / usage notice (`dc:rights`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rights: Option<String>,
    /// Capture timestamp (`exif:DateTimeOriginal` / ISO-8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<String>,
    /// Camera manufacturer (`tiff:Make`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// Camera model (`tiff:Model`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    /// Lens model (`aux:Lens` / `exifEX:LensModel`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    /// EXIF/TIFF orientation (`1..=8`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orientation: Option<Orientation>,
    /// Capture GPS coordinates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gps: Option<GpsCoords>,
    /// IPTC Core attribution and location fields.
    pub iptc: IptcCore,
    /// Hierarchical semantic tags (`A|B|C`).
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub tags: BTreeSet<TagPath>,
}

impl AssetMetadata {
    /// Validates nested coordinates.
    pub fn validate(&self) -> Result<()> {
        if let Some(gps) = &self.gps {
            gps.validate()?;
        }
        Ok(())
    }
}

/// Content-addressed canonical asset record resolved from [`crate::crdt::CatalogState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    /// Content-addressed `blake3` digest of the original file bytes.
    pub id: AssetId,
    /// Original byte size when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    /// Normalized file format or extension (e.g. `"CR3"`, `"JPG"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Companion pair/burst grouping key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_key: Option<PairKey>,
    /// Canonical MWG/IPTC/XMP metadata.
    pub metadata: AssetMetadata,
    /// Known physical replica bindings across endpoints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<LocationBinding>,
    /// Non-destructive edit variants keyed by [`VariantId`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<VariantId, Variant>,
}

/// Semantic role of a collection node in the catalog hierarchy.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CollectionRole {
    /// Ordered static album / Lightroom Collection.
    #[default]
    Album,
    /// Saved-query smart album / Smart Collection.
    SmartAlbum,
    /// Hierarchical folder of collections (Lightroom Collection Set).
    Set,
    /// Capture One Project container.
    Project,
    /// Capture One Group container.
    Group,
}

/// Composable query predicate for smart collections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "arg", rename_all = "snake_case")]
pub enum SmartPredicate {
    /// Logical conjunction (`all`).
    And(Vec<SmartPredicate>),
    /// Logical disjunction (`any`).
    Or(Vec<SmartPredicate>),
    /// Logical negation.
    Not(Box<SmartPredicate>),
    /// Matches assets with `rating >= value`.
    RatingGte(Rating),
    /// Matches assets with `rating == value`.
    RatingEq(Rating),
    /// Matches assets with the given culling flag.
    FlagIs(Flag),
    /// Matches assets with the given color label (case-insensitive).
    ColorLabelIs(ColorLabel),
    /// Matches assets carrying the exact [`TagPath`].
    HasTag(TagPath),
    /// Matches assets carrying any tag in the subtree rooted at [`TagPath`].
    TagSubtree(TagPath),
    /// Case-insensitive substring match against `camera_make` or `camera_model`.
    CameraContains(String),
    /// Matches assets having at least one location whose URI starts with prefix.
    EndpointPrefix(String),
    /// Matches assets having (`true`) or lacking (`false`) any present physical location.
    HasPresentLocation(bool),
}

impl SmartPredicate {
    /// Evaluates this predicate against a resolved [`Asset`].
    pub fn matches(&self, asset: &Asset) -> bool {
        match self {
            Self::And(preds) => preds.iter().all(|p| p.matches(asset)),
            Self::Or(preds) => preds.iter().any(|p| p.matches(asset)),
            Self::Not(pred) => !pred.matches(asset),
            Self::RatingGte(min) => asset.metadata.rating.as_i8() >= min.as_i8(),
            Self::RatingEq(exact) => asset.metadata.rating == *exact,
            Self::FlagIs(flag) => asset.metadata.flag == *flag,
            Self::ColorLabelIs(label) => asset
                .metadata
                .color_label
                .as_ref()
                .is_some_and(|l| l.canonical_key() == label.canonical_key()),
            Self::HasTag(tag) => asset.metadata.tags.contains(tag),
            Self::TagSubtree(root) => asset.metadata.tags.iter().any(|t| t.is_in_subtree(root)),
            Self::CameraContains(needle) => {
                let q = needle.to_ascii_lowercase();
                [
                    asset.metadata.camera_make.as_deref(),
                    asset.metadata.camera_model.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|s| s.to_ascii_lowercase().contains(&q))
            }
            Self::EndpointPrefix(prefix) => asset
                .locations
                .iter()
                .any(|loc| loc.endpoint_uri.as_str().starts_with(prefix)),
            Self::HasPresentLocation(want) => {
                asset.locations.iter().any(|loc| loc.present) == *want
            }
        }
    }

    /// Validates nested predicate depth and string fields.
    pub fn validate(&self) -> Result<()> {
        self.validate_depth(0)
    }

    fn validate_depth(&self, depth: usize) -> Result<()> {
        if depth > 32 {
            return Err(CatalogError::invalid_field(
                "smart_query",
                "predicate nesting exceeds 32 levels",
            ));
        }
        match self {
            Self::And(items) | Self::Or(items) => {
                for item in items {
                    item.validate_depth(depth + 1)?;
                }
            }
            Self::Not(inner) => inner.validate_depth(depth + 1)?,
            Self::CameraContains(s) | Self::EndpointPrefix(s) => {
                check_clean_text("smart_query.pattern", s, 256)?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// Collection payload kind (`Static`, `Smart`, or `Container`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CollectionKind {
    /// Ordered list of explicit `(asset_id, variant_id)` items.
    Static {
        /// Ordered items in this album.
        items: Vec<VariantRef>,
    },
    /// Dynamically evaluated query predicate.
    Smart {
        /// Saved query predicate.
        query: SmartPredicate,
    },
    /// Structural container (Collection Set / Project / Group).
    Container,
}

/// Hierarchical collection node resolved from [`crate::crdt::CatalogState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collection {
    /// Stable collection identifier.
    pub id: CollectionId,
    /// Display name.
    pub name: String,
    /// Optional parent collection/set/project/group ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<CollectionId>,
    /// Collection semantic role.
    pub role: CollectionRole,
    /// Payload kind (`Static`, `Smart`, or `Container`).
    pub kind: CollectionKind,
    /// Sort order among sibling collections.
    #[serde(default)]
    pub sort_order: i64,
}
