use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, ops,
    str::FromStr,
};

pub use mudroom_core::{
    ArtifactRole, CaptureFingerprint, LocationDef, LocationId, LocationKind, LocationRole,
    LocationTrust, LocationUsageRole, LocationWanted, ReachabilityState, ReplicaKey,
    ReplicaPresence, ReplicaState,
};
use mudroom_core::{
    AssetId, CmpOp, EndpointUri, ProvenanceQual, RelPath, WorkspaceDoc, parse_timestamp_utc_ms,
    redact_uri_credentials, strip_uri_credentials, uri_has_inline_password,
};
use serde::{Deserialize, Serialize};

use crate::{
    crdt::CatalogState,
    error::{CatalogError, Result},
};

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

/// Hybrid Logical Clock timestamp `(wall_ms, logical, actor_id)` with a strict total order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HlcTimestamp {
    /// Physical wall clock milliseconds since Unix epoch.
    pub wall_ms: i64,
    /// Logical monotonic sub-millisecond counter.
    pub logical: u32,
    /// Globally unique actor/device identifier breaking ties deterministically.
    pub actor_id: ActorId,
}

impl HlcTimestamp {
    /// Constructs a new HLC timestamp.
    pub const fn new(wall_ms: i64, logical: u32, actor_id: ActorId) -> Self {
        Self {
            wall_ms,
            logical,
            actor_id,
        }
    }
}

/// Monotonic Hybrid Logical Clock generator for a single actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlcClock {
    last: HlcTimestamp,
}

impl HlcClock {
    /// Initializes an actor clock at `initial_wall_ms`.
    pub const fn new(actor_id: ActorId, initial_wall_ms: i64) -> Self {
        Self {
            last: HlcTimestamp::new(initial_wall_ms, 0, actor_id),
        }
    }

    /// Returns the most recently emitted timestamp.
    pub const fn last(&self) -> &HlcTimestamp {
        &self.last
    }

    fn advance_logical(&mut self) {
        if let Some(next) = self.last.logical.checked_add(1) {
            self.last.logical = next;
        } else if let Some(next_wall) = self.last.wall_ms.checked_add(1) {
            self.last.wall_ms = next_wall;
            self.last.logical = 0;
        }
    }

    /// Advances the clock for a local event at `now_ms`.
    pub fn tick(&mut self, now_ms: i64) -> HlcTimestamp {
        if now_ms > self.last.wall_ms {
            self.last.wall_ms = now_ms;
            self.last.logical = 0;
        } else {
            self.advance_logical();
        }
        self.last.clone()
    }

    /// Advances the clock upon observing a `remote` HLC timestamp at local `now_ms`.
    pub fn receive(&mut self, now_ms: i64, remote: &HlcTimestamp) -> HlcTimestamp {
        let max_wall = now_ms.max(self.last.wall_ms).max(remote.wall_ms);
        if max_wall == self.last.wall_ms && max_wall == remote.wall_ms {
            let max_log = self.last.logical.max(remote.logical);
            self.last.logical = max_log;
            self.advance_logical();
        } else if max_wall == self.last.wall_ms {
            self.advance_logical();
        } else if max_wall == remote.wall_ms {
            self.last.wall_ms = max_wall;
            self.last.logical = remote.logical;
            self.advance_logical();
        } else {
            self.last.wall_ms = max_wall;
            self.last.logical = 0;
        }
        self.last.clone()
    }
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

    /// Returns true if this is the canonical `"master"` variant.
    pub fn is_master(&self) -> bool {
        self.0 == "master"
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
    /// Semantic role of this binding (`Original`, `BackupCopy`, `SmartPreview`, `PreviewCache`).
    #[serde(default)]
    pub role: LocationRole,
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

/// Atomic non-destructive edit recipe bundled across causal revisions so concurrent edits
/// never interleave `look_profile_id`, `edit_delta`, and `foreign_passthrough` into a Frankenstein grade.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EditRecipe {
    /// Optional `LookProfile` identifier applied before `edit_delta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look_profile_id: Option<String>,
    /// Parametric edit adjustments.
    #[serde(default)]
    pub edit_delta: EditDelta,
    /// Verbatim foreign-namespace adjustment payloads keyed by namespace/tool (e.g. `"crs"`, `"darktable"`, `"cos"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub foreign_passthrough: BTreeMap<String, String>,
}

impl EditRecipe {
    /// Validates recipe fields, passthrough namespace keys, and nested `EditDelta`.
    pub fn validate(&self) -> Result<()> {
        if let Some(lp) = &self.look_profile_id {
            check_clean_text("edit_recipe.look_profile_id", lp, 256)?;
        }
        for ns in self.foreign_passthrough.keys() {
            check_clean_text("edit_recipe.foreign_passthrough.namespace", ns, 128)?;
        }
        self.edit_delta.validate()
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

    /// Extracts an atomic [`EditRecipe`] from this variant.
    pub fn recipe(&self) -> EditRecipe {
        EditRecipe {
            look_profile_id: self.look_profile_id.clone(),
            edit_delta: self.edit_delta.clone(),
            foreign_passthrough: self.foreign_passthrough.clone(),
        }
    }

    /// Constructs a [`Variant`] from an atomic [`EditRecipe`].
    pub fn from_recipe(
        id: VariantId,
        name: Option<String>,
        is_master: bool,
        recipe: EditRecipe,
    ) -> Self {
        Self {
            id,
            name,
            is_master,
            look_profile_id: recipe.look_profile_id,
            edit_delta: recipe.edit_delta,
            foreign_passthrough: recipe.foreign_passthrough,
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

/// User choice when resolving a concurrent [`VariantConflict`] head pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolutionChoice {
    /// Keep the winning/primary recipe (`A`) and supersede the conflicting alternate (`B`).
    KeepA,
    /// Replace the primary recipe with the conflicting alternate (`B`) and supersede `A`.
    KeepB,
    /// Keep `A` on the primary variant and promote `B` to a permanent non-conflict Virtual Copy.
    KeepBoth,
}

/// Projected concurrent edit conflict on a `(asset_id, variant_id)` from `VariantRecipeMvr`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariantConflict {
    /// Target asset ID.
    pub asset_id: AssetId,
    /// Primary variant ID (`"master"`, etc.).
    pub variant_id: VariantId,
    /// Winning (highest-HLC) head revision currently rendered as `variant_id`.
    pub winning_rev: HlcTimestamp,
    /// Winning atomic recipe (`A`).
    pub winning_recipe: EditRecipe,
    /// Optional batch ID associated with `winning_rev`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winning_batch_id: Option<BatchId>,
    /// Deterministic virtual copy ID projecting the conflicting alternate head.
    pub conflict_variant_id: VariantId,
    /// Conflicting concurrent head revision (`B`).
    pub conflict_rev: HlcTimestamp,
    /// Conflicting atomic recipe (`B`).
    pub conflict_recipe: EditRecipe,
    /// Optional batch ID associated with `conflict_rev`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_batch_id: Option<BatchId>,
}

/// Resolved synced replica entry keyed by `(location_id, rel_path)` on [`Asset`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaEntry {
    /// Stable synced storage location ID.
    pub location_id: LocationId,
    /// Traversal-jailed relative path under the location.
    pub rel_path: RelPath,
    /// Synced replica availability, verification, and sidecar state.
    #[serde(flatten)]
    pub state: ReplicaState,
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
    /// Typed metadata assertions keyed by normalized [`TagKey`] (active `Human` or un-suppressed `Auto`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub typed_tags: BTreeMap<TagKey, TypedTagEntry>,
    /// Explicit `Rejected` tombstones suppressing future `Auto` emissions.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rejected_tags: BTreeMap<TagKey, TagProvenance>,
    /// Detected or human-annotated face/subject regions in oriented normalized coordinates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub face_regions: Vec<FaceRegion>,
}

impl AssetMetadata {
    /// Validates nested coordinates, typed tags, rejected tombstones, and face regions.
    pub fn validate(&self) -> Result<()> {
        if let Some(gps) = &self.gps {
            gps.validate()?;
        }
        for (k, entry) in &self.typed_tags {
            if &entry.key != k {
                return Err(CatalogError::invalid_field(
                    "typed_tags",
                    format!("key mismatch: map key '{k}' vs entry '{}'", entry.key),
                ));
            }
            entry.validate()?;
        }
        for prov in self.rejected_tags.values() {
            prov.validate()?;
            if !matches!(prov, TagProvenance::Rejected { .. }) {
                return Err(CatalogError::invalid_field(
                    "rejected_tags",
                    "entry must have Rejected provenance",
                ));
            }
        }
        for region in &self.face_regions {
            region.validate()?;
        }
        Ok(())
    }
}

/// Normalized typed-tag identifier `(namespace, name)` serialized as `"<namespace>|<name>"`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TagKey {
    namespace: String,
    name: String,
}

impl TagKey {
    /// Known canonical namespaces for shorthand parsing.
    const KNOWN_NAMESPACES: &[&str] = &[
        "kw", "person", "exif", "cull", "geo", "time", "region", "semantic", "pass", "sys",
    ];

    /// Constructs and validates a [`TagKey`] from explicit `namespace` and `name`.
    pub fn new(namespace: &str, name: &str) -> Result<Self> {
        let ns = namespace.trim().to_ascii_lowercase();
        if ns.is_empty()
            || ns.len() > 64
            || !ns
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(CatalogError::invalid_field(
                "tag_key.namespace",
                format!("must be 1..=64 ASCII [a-z0-9_-], got '{namespace}'"),
            ));
        }
        let nm = name.trim();
        check_clean_text("tag_key.name", nm, 512)?;
        if nm.contains('|') {
            let mut segs = Vec::new();
            for seg in nm.split('|') {
                let s = seg.trim();
                if s.is_empty() {
                    return Err(CatalogError::invalid_field(
                        "tag_key.name",
                        format!("empty hierarchy segment in '{nm}'"),
                    ));
                }
                segs.push(s);
            }
            return Ok(Self {
                namespace: ns,
                name: segs.join("|"),
            });
        }
        Ok(Self {
            namespace: ns,
            name: nm.to_owned(),
        })
    }

    /// Parses a user-facing key (`exif.iso`, `exif|iso`, `custom.score`, or `Place|Japan` -> `kw|Place|Japan`).
    pub fn parse_user(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        check_clean_text("tag_key", trimmed, 576)?;
        if let Some((ns, rest)) = trimmed.split_once('|') {
            let ns_lc = ns.trim().to_ascii_lowercase();
            if Self::KNOWN_NAMESPACES.contains(&ns_lc.as_str()) {
                return Self::new(&ns_lc, rest);
            }
        }
        if let Some((ns, rest)) = trimmed.split_once('.') {
            let ns_lc = ns.trim().to_ascii_lowercase();
            if !ns_lc.is_empty()
                && !rest.trim().is_empty()
                && ns_lc
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Self::new(&ns_lc, rest);
            }
        }
        Self::new("kw", trimmed)
    }

    /// Parses the serialized `"<namespace>|<name>"` wire format.
    pub fn parse_wire(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if let Some((ns, rest)) = trimmed.split_once('|') {
            return Self::new(ns, rest);
        }
        Self::parse_user(trimmed)
    }

    /// Normalized lowercase namespace (`kw`, `person`, `exif`, `cull`, `geo`, `time`, `pass`, `semantic`, ...).
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Normalized name within the namespace.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Canonical `"<namespace>|<name>"` key string.
    pub fn canonical_key(&self) -> String {
        format!("{}|{}", self.namespace, self.name)
    }
}

impl fmt::Display for TagKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}|{}", self.namespace, self.name)
    }
}

impl FromStr for TagKey {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        Self::parse_wire(s)
    }
}

impl TryFrom<String> for TagKey {
    type Error = CatalogError;
    fn try_from(s: String) -> Result<Self> {
        Self::parse_wire(&s)
    }
}

impl From<TagKey> for String {
    fn from(k: TagKey) -> Self {
        k.canonical_key()
    }
}

/// Discriminator for [`TagValue`] storage and query pushdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagKind {
    /// Hierarchical or flat keyword string (`A|B|C`).
    Keyword,
    /// Finite floating-point or integer measurement.
    Number,
    /// UTC epoch milliseconds + optional original timezone offset.
    Timestamp,
    /// WGS-84 `(lat, lon)` coordinate.
    Geo,
}

impl TagKind {
    /// Canonical lowercase representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keyword => "keyword",
            Self::Number => "number",
            Self::Timestamp => "timestamp",
            Self::Geo => "geo",
        }
    }
}

impl fmt::Display for TagKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TagKind {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "keyword" | "kw" | "text" => Ok(Self::Keyword),
            "number" | "num" | "float" | "int" => Ok(Self::Number),
            "timestamp" | "ts" | "time" | "date" => Ok(Self::Timestamp),
            "geo" | "gps" | "coords" => Ok(Self::Geo),
            _ => Err(CatalogError::invalid_field(
                "tag_kind",
                format!("expected keyword|number|timestamp|geo, got '{s}'"),
            )),
        }
    }
}

/// Typed tag assertion payload rejecting non-finite numbers and out-of-bounds coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TagValue {
    /// Hierarchical or flat keyword string.
    Keyword {
        /// Keyword value.
        value: String,
    },
    /// Finite numeric value with optional display unit (`mm`, `ev`, `s`, `iso`, `px`).
    Number {
        /// Finite numeric value.
        value: f64,
        /// Optional unit label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
    },
    /// UTC epoch milliseconds + optional original timezone offset in minutes.
    Timestamp {
        /// UTC epoch milliseconds.
        utc_ms: i64,
        /// Optional original timezone offset in minutes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset_minutes: Option<i16>,
    },
    /// WGS-84 geographic coordinates.
    Geo {
        /// Latitude in `-90.0..=90.0`.
        lat: f64,
        /// Longitude in `-180.0..=180.0`.
        lon: f64,
        /// Optional altitude in meters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        altitude_m: Option<f64>,
    },
}

impl TagValue {
    /// Returns the [`TagKind`] discriminator for this value.
    pub const fn kind(&self) -> TagKind {
        match self {
            Self::Keyword { .. } => TagKind::Keyword,
            Self::Number { .. } => TagKind::Number,
            Self::Timestamp { .. } => TagKind::Timestamp,
            Self::Geo { .. } => TagKind::Geo,
        }
    }

    /// Validates finiteness, string cleanliness, and geographic/timezone bounds.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Keyword { value } => check_clean_text("tag_value.keyword", value, 512),
            Self::Number { value, unit } => {
                check_finite("tag_value.number", *value)?;
                if let Some(u) = unit {
                    check_clean_text("tag_value.unit", u, 32)?;
                }
                Ok(())
            }
            Self::Timestamp { offset_minutes, .. } => {
                if let Some(off) = offset_minutes
                    && !(-1440..=1440).contains(off)
                {
                    return Err(CatalogError::invalid_field(
                        "tag_value.offset_minutes",
                        format!("must be in -1440..=1440, got {off}"),
                    ));
                }
                Ok(())
            }
            Self::Geo {
                lat,
                lon,
                altitude_m,
            } => {
                check_finite("tag_value.geo.lat", *lat)?;
                check_finite("tag_value.geo.lon", *lon)?;
                if !(-90.0..=90.0).contains(lat) {
                    return Err(CatalogError::invalid_field(
                        "tag_value.geo.lat",
                        "must be in -90.0..=90.0",
                    ));
                }
                if !(-180.0..=180.0).contains(lon) {
                    return Err(CatalogError::invalid_field(
                        "tag_value.geo.lon",
                        "must be in -180.0..=180.0",
                    ));
                }
                if let Some(alt) = altitude_m {
                    check_finite("tag_value.geo.altitude_m", *alt)?;
                }
                Ok(())
            }
        }
    }
}

/// High-level provenance category for query filtering (`human`, `auto`, `rejected`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceKind {
    /// Human-authored or human-confirmed assertion.
    Human,
    /// Machine/pipeline auto-generated assertion.
    Auto,
    /// Explicit user dismissal tombstone.
    Rejected,
}

impl ProvenanceKind {
    /// Canonical lowercase representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Auto => "auto",
            Self::Rejected => "rejected",
        }
    }
}

impl From<ProvenanceQual> for ProvenanceKind {
    fn from(q: ProvenanceQual) -> Self {
        match q {
            ProvenanceQual::Human => Self::Human,
            ProvenanceQual::Auto => Self::Auto,
            ProvenanceQual::Rejected => Self::Rejected,
        }
    }
}

/// Reason a machine-proposed tag or region was dismissed by a user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// User dismissed a proposed auto-tag.
    DismissedAutoTag,
    /// False positive box (statue, poster, reflection).
    NotAFace,
    /// Specific misattribution suppressed for a region.
    WrongPerson(String),
    /// Background stranger/crowd explicitly hidden.
    IgnoredCluster,
    /// Free-form rejection note.
    Custom(String),
}

impl RejectReason {
    /// Validates nested text fields.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::WrongPerson(s) | Self::Custom(s) => check_clean_text("reject_reason", s, 128),
            Self::DismissedAutoTag | Self::NotAFace | Self::IgnoredCluster => Ok(()),
        }
    }
}

/// Explicit provenance metadata on a typed tag assertion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provenance", rename_all = "snake_case")]
pub enum TagProvenance {
    /// Created, confirmed, or edited by a human actor.
    Human {
        /// Acting user/device identifier.
        actor_id: ActorId,
    },
    /// Emitted by an automated pipeline pass (`confidence in 0.0..=1.0`).
    Auto {
        /// Model name (e.g. `"siglip2"`).
        model: String,
        /// Model version string (e.g. `"v1"`).
        model_version: String,
        /// Confidence score in `0.0..=1.0`.
        confidence: f32,
    },
    /// Explicit user dismissal tombstone preventing future `Auto` re-emission.
    Rejected {
        /// Acting user/device identifier.
        actor_id: ActorId,
        /// Optional rejection reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<RejectReason>,
    },
}

impl TagProvenance {
    /// Returns the [`ProvenanceKind`] category.
    pub const fn kind(&self) -> ProvenanceKind {
        match self {
            Self::Human { .. } => ProvenanceKind::Human,
            Self::Auto { .. } => ProvenanceKind::Auto,
            Self::Rejected { .. } => ProvenanceKind::Rejected,
        }
    }

    /// Returns confidence if `Auto`.
    pub const fn confidence(&self) -> Option<f32> {
        match self {
            Self::Auto { confidence, .. } => Some(*confidence),
            _ => None,
        }
    }

    /// Validates strings and finite `0.0..=1.0` confidence bounds.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Human { .. } => Ok(()),
            Self::Auto {
                model,
                model_version,
                confidence,
            } => {
                check_clean_text("provenance.model", model, 128)?;
                check_clean_text("provenance.model_version", model_version, 128)?;
                if !confidence.is_finite() || !(0.0..=1.0).contains(confidence) {
                    return Err(CatalogError::invalid_field(
                        "provenance.confidence",
                        format!("must be finite in 0.0..=1.0, got {confidence}"),
                    ));
                }
                Ok(())
            }
            Self::Rejected { reason, .. } => {
                if let Some(r) = reason {
                    r.validate()?;
                }
                Ok(())
            }
        }
    }
}

/// Resolved active typed tag entry stored on [`AssetMetadata::typed_tags`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypedTagEntry {
    /// Normalized `(namespace, name)` key.
    pub key: TagKey,
    /// Typed value.
    pub value: TagValue,
    /// Active provenance (`Human` or `Auto`).
    pub provenance: TagProvenance,
}

impl TypedTagEntry {
    /// Validates key, value, and provenance (must not be `Rejected`).
    pub fn validate(&self) -> Result<()> {
        self.value.validate()?;
        self.provenance.validate()?;
        if matches!(self.provenance, TagProvenance::Rejected { .. }) {
            return Err(CatalogError::invalid_field(
                "typed_tag_entry.provenance",
                "active typed_tags entry must be Human or Auto",
            ));
        }
        Ok(())
    }
}

const fn is_false(b: &bool) -> bool {
    !*b
}

/// Content-addressed canonical asset record resolved from [`crate::crdt::CatalogState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    /// Content-addressed `blake3` digest of the original file bytes (or surrogate ID while offline).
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
    /// True when `id` is a temporary offline surrogate awaiting original bytes promotion.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_surrogate: bool,
    /// Content-independent capture & perceptual fingerprint for cross-ingest matching.
    #[serde(default, skip_serializing_if = "CaptureFingerprint::is_empty")]
    pub fingerprint: CaptureFingerprint,
    /// Canonical MWG/IPTC/XMP metadata.
    pub metadata: AssetMetadata,
    /// Known physical replica bindings across endpoints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<LocationBinding>,
    /// Synced multi-path location ledger entries keyed by `(location_id, rel_path)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replicas: Vec<ReplicaEntry>,
    /// Non-destructive edit variants keyed by [`VariantId`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<VariantId, Variant>,
    /// Unresolved concurrent edit conflict heads projected from `VariantRecipeMvr`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variant_conflicts: Vec<VariantConflict>,
}

impl Asset {
    /// Returns `true` when at least one `Original` or `BackupCopy` replica/location is known to exist globally.
    pub fn has_known_original(&self) -> bool {
        let from_replicas = self
            .replicas
            .iter()
            .any(|r| r.state.role.is_original_tier() && r.state.presence.is_available());
        from_replicas
            || self
                .locations
                .iter()
                .any(|loc| loc.present && loc.role.is_original_tier())
    }

    fn is_projected_location(
        &self,
        loc: &LocationBinding,
        defs: &BTreeMap<LocationId, LocationDef>,
    ) -> bool {
        self.replicas.iter().any(|r| {
            r.rel_path == loc.rel_path
                && defs
                    .get(&r.location_id)
                    .and_then(|d| d.canonical_uri.as_deref())
                    .and_then(|u| EndpointUri::parse(u).ok())
                    .is_some_and(|ep| ep == loc.endpoint_uri)
        })
    }

    /// Returns `true` when at least one `Original` or `BackupCopy` replica/location is known on a non-dead [`LocationDef`].
    pub fn has_known_original_with_defs(&self, defs: &BTreeMap<LocationId, LocationDef>) -> bool {
        let from_replicas = self.replicas.iter().any(|r| {
            r.state.role.is_original_tier()
                && r.state.presence.is_available()
                && defs
                    .get(&r.location_id)
                    .is_none_or(LocationDef::is_non_dead)
        });
        from_replicas
            || self.locations.iter().any(|loc| {
                !self.is_projected_location(loc, defs)
                    && loc.present
                    && loc.role.is_original_tier()
                    && defs
                        .get(&LocationId::from_uri(&loc.endpoint_uri))
                        .is_none_or(LocationDef::is_non_dead)
            })
    }

    /// Returns `true` when at least one `Original` or `BackupCopy` is reachable on *this* device right now.
    pub fn is_reachable_here(
        &self,
        defs: &BTreeMap<LocationId, LocationDef>,
        local_reachability: &BTreeMap<LocationId, ReachabilityState>,
        local_aliases: &BTreeMap<LocationId, EndpointUri>,
    ) -> bool {
        let replica_reachable = self.replicas.iter().any(|r| {
            if !r.state.role.is_original_tier()
                || !r.state.presence.is_available()
                || defs.get(&r.location_id).is_some_and(|d| !d.is_non_dead())
            {
                return false;
            }
            match local_reachability.get(&r.location_id) {
                Some(ReachabilityState::Online { .. }) => true,
                Some(_) => false,
                None => local_aliases.contains_key(&r.location_id),
            }
        });
        if replica_reachable {
            return true;
        }
        self.locations.iter().any(|loc| {
            !self.is_projected_location(loc, defs)
                && loc.present
                && loc.role.is_original_tier()
                && {
                    let lid = LocationId::from_uri(&loc.endpoint_uri);
                    defs.get(&lid).is_none_or(LocationDef::is_non_dead)
                        && !matches!(
                            local_reachability.get(&lid),
                            Some(
                                ReachabilityState::Offline { .. }
                                    | ReachabilityState::AuthNeeded { .. }
                                    | ReachabilityState::Degraded { .. }
                            )
                        )
                }
        })
    }

    /// Counts distinct non-dead `location_id`s holding an available `Original` or `BackupCopy`.
    /// Multiple paths on the same `location_id` count as 1 location for `min_copies` redundancy.
    pub fn distinct_non_dead_copy_locations(
        &self,
        defs: &BTreeMap<LocationId, LocationDef>,
    ) -> usize {
        let mut distinct: BTreeSet<LocationId> = BTreeSet::new();
        for r in &self.replicas {
            if r.state.role.is_original_tier()
                && r.state.presence.is_available()
                && defs
                    .get(&r.location_id)
                    .is_none_or(LocationDef::is_non_dead)
            {
                distinct.insert(r.location_id.clone());
            }
        }
        for loc in &self.locations {
            if !self.is_projected_location(loc, defs) && loc.present && loc.role.is_original_tier()
            {
                let lid = LocationId::from_uri(&loc.endpoint_uri);
                if defs.get(&lid).is_none_or(LocationDef::is_non_dead) {
                    distinct.insert(lid);
                }
            }
        }
        distinct.len()
    }

    /// Returns `true` when at least `required_copies` distinct non-dead locations hold an original-tier copy.
    pub fn satisfies_min_copies(
        &self,
        defs: &BTreeMap<LocationId, LocationDef>,
        required_copies: u32,
    ) -> bool {
        let count = u32::try_from(self.distinct_non_dead_copy_locations(defs)).unwrap_or(u32::MAX);
        count >= required_copies
    }

    /// Returns `true` when at least one `Original` or `BackupCopy` location is currently present.
    pub fn has_present_original(&self) -> bool {
        self.has_known_original()
    }

    /// Returns `true` when no full original (`Original` or `BackupCopy`) is currently present
    /// (even if `SmartPreview` / `PreviewCache` locations are attached).
    pub fn is_offline(&self) -> bool {
        !self.has_known_original()
    }
}

pub(crate) fn truncate_clean_text(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_owned()
}

/// Tombstone redirect mapping an offline surrogate or preview-only [`AssetId`] to its canonical
/// content-addressed `blake3` [`AssetId`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetAlias {
    /// Retired surrogate or preview-only asset ID.
    pub from_id: AssetId,
    /// Canonical target `blake3` asset ID.
    pub to_id: AssetId,
    /// Optional human/system promotion rationale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AssetAlias {
    /// Validates that `from_id != to_id` and `reason` contains no control characters.
    pub fn validate(&self) -> Result<()> {
        if self.from_id == self.to_id {
            return Err(CatalogError::invalid_field(
                "asset_alias.to_id",
                "from_id and to_id must be distinct",
            ));
        }
        if let Some(ref r) = self.reason {
            check_clean_text("asset_alias.reason", r, 512)?;
        }
        Ok(())
    }
}

/// Resolution lifecycle status of a Tier 3 [`LinkSuggestion`].
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LinkSuggestionStatus {
    /// Awaiting user confirmation or rejection.
    #[default]
    Pending,
    /// Confirmed and applied to the catalog.
    Confirmed,
    /// Explicitly rejected by user; suppressed on future scans.
    Rejected,
}

impl LinkSuggestionStatus {
    /// Canonical lowercase representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
        }
    }
}

impl fmt::Display for LinkSuggestionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LinkSuggestionStatus {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "confirmed" => Ok(Self::Confirmed),
            "rejected" => Ok(Self::Rejected),
            other => Err(CatalogError::invalid_field(
                "link_suggestion.status",
                format!("unknown status '{other}'"),
            )),
        }
    }
}

/// Proposed mutation when a Tier 3 [`LinkSuggestion`] is confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkActionKind {
    /// Promote an offline surrogate `target_asset_id` to canonical `incoming_asset_id`.
    PromoteSurrogate,
    /// Attach `incoming_location` (preview/backup/original) onto existing `target_asset_id`.
    AttachLocation,
}

impl LinkActionKind {
    /// Canonical lowercase representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PromoteSurrogate => "promote_surrogate",
            Self::AttachLocation => "attach_location",
        }
    }
}

impl fmt::Display for LinkActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LinkActionKind {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "promote_surrogate" => Ok(Self::PromoteSurrogate),
            "attach_location" => Ok(Self::AttachLocation),
            other => Err(CatalogError::invalid_field(
                "link_suggestion.action",
                format!("unknown action '{other}'"),
            )),
        }
    }
}

/// Tier 3 ambiguous or lower-confidence cross-ingest link candidate requiring user confirmation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkSuggestion {
    /// Deterministic suggestion identifier (`ls-<16hex>`).
    pub id: String,
    /// Proposed link/promotion action.
    pub action: LinkActionKind,
    /// Existing catalog asset ID (surrogate or canonical target).
    pub target_asset_id: AssetId,
    /// Incoming file `blake3` asset ID.
    pub incoming_asset_id: AssetId,
    /// Incoming physical location binding.
    pub incoming_location: LocationBinding,
    /// Incoming capture fingerprint.
    #[serde(default, skip_serializing_if = "CaptureFingerprint::is_empty")]
    pub incoming_fingerprint: CaptureFingerprint,
    /// Normalized match confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Human-readable rationale explaining matching signals or tie ambiguity.
    pub rationale: String,
    /// Current suggestion status (`pending`, `confirmed`, `rejected`).
    #[serde(default)]
    pub status: LinkSuggestionStatus,
}

impl LinkSuggestion {
    /// Computes a deterministic `ls-<16hex>` identifier for a candidate link pair and path.
    pub fn deterministic_id(
        action: LinkActionKind,
        target_asset_id: AssetId,
        incoming_asset_id: AssetId,
        location: &LocationBinding,
    ) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"mudroom:link-suggestion:v1\0");
        h.update(action.as_str().as_bytes());
        h.update(b"\0");
        h.update(target_asset_id.to_hex().as_bytes());
        h.update(b"\0");
        h.update(incoming_asset_id.to_hex().as_bytes());
        h.update(b"\0");
        h.update(location.endpoint_uri.as_str().as_bytes());
        h.update(b"\0");
        h.update(location.rel_path.as_str().as_bytes());
        let hex = h.finalize().to_hex();
        format!("ls-{}", &hex[..16])
    }

    /// Validates suggestion fields and finite confidence in `0.0..=1.0`.
    pub fn validate(&self) -> Result<()> {
        check_clean_text("link_suggestion.id", &self.id, 128)?;
        check_clean_text("link_suggestion.rationale", &self.rationale, 1024)?;
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err(CatalogError::invalid_field(
                "link_suggestion.confidence",
                format!("must be finite in 0.0..=1.0, got {}", self.confidence),
            ));
        }
        self.incoming_fingerprint.validate().map_err(|e| {
            CatalogError::invalid_field("link_suggestion.fingerprint", e.to_string())
        })?;
        Ok(())
    }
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

/// Comparison operator for [`SmartPredicate`] numeric and timestamp filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumberOp {
    /// `<`
    Lt,
    /// `<=`
    Lte,
    /// `=`
    Eq,
    /// `!=`
    Neq,
    /// `>=`
    Gte,
    /// `>`
    Gt,
}

impl NumberOp {
    /// Evaluates `lhs <op> rhs` for finite `f64` values.
    pub fn matches_f64(self, lhs: f64, rhs: f64) -> bool {
        match self {
            Self::Lt => lhs < rhs,
            Self::Lte => lhs <= rhs,
            Self::Eq => (lhs - rhs).abs() <= 1e-9,
            Self::Neq => (lhs - rhs).abs() > 1e-9,
            Self::Gte => lhs >= rhs,
            Self::Gt => lhs > rhs,
        }
    }

    /// Evaluates `lhs <op> rhs` for `i64` timestamps or counts.
    pub const fn matches_i64(self, lhs: i64, rhs: i64) -> bool {
        match self {
            Self::Lt => lhs < rhs,
            Self::Lte => lhs <= rhs,
            Self::Eq => lhs == rhs,
            Self::Neq => lhs != rhs,
            Self::Gte => lhs >= rhs,
            Self::Gt => lhs > rhs,
        }
    }

    /// Evaluates `lhs <op> rhs` for `u32` counts.
    pub const fn matches_u32(self, lhs: u32, rhs: u32) -> bool {
        match self {
            Self::Lt => lhs < rhs,
            Self::Lte => lhs <= rhs,
            Self::Eq => lhs == rhs,
            Self::Neq => lhs != rhs,
            Self::Gte => lhs >= rhs,
            Self::Gt => lhs > rhs,
        }
    }
}

impl From<CmpOp> for NumberOp {
    fn from(op: CmpOp) -> Self {
        match op {
            CmpOp::Lt => Self::Lt,
            CmpOp::Lte => Self::Lte,
            CmpOp::Eq => Self::Eq,
            CmpOp::Neq => Self::Neq,
            CmpOp::Gte => Self::Gte,
            CmpOp::Gt => Self::Gt,
        }
    }
}

/// String matching mode for [`SmartPredicate::KeywordMatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeywordMatchMode {
    /// Case-insensitive exact match.
    Exact,
    /// Hierarchical subtree match (`value` or `value|*`).
    Subtree,
    /// Case-insensitive substring match.
    Contains,
}

/// Structural asset field check for [`SmartPredicate::HasField`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "field", content = "key", rename_all = "snake_case")]
pub enum AssetFieldKind {
    /// GPS coordinates (`asset.metadata.gps` or `geo|coords`).
    Gps,
    /// Face/object regions (`region|*` or `pass|face_count > 0`).
    Regions,
    /// Asset title (`dc:title`).
    Title,
    /// Asset caption/description (`dc:description`).
    Description,
    /// Any active keyword or typed tag.
    Tags,
    /// Capture timestamp.
    CaptureTime,
    /// Camera make or model.
    Camera,
    /// Lens model.
    Lens,
    /// Color label.
    ColorLabel,
    /// At least one physical replica binding.
    Location,
    /// At least one present/online physical replica binding.
    PresentLocation,
    /// Arbitrary typed tag key.
    Named(TagKey),
}

/// Source classification for materialized `typed_tags` rows across all 3 query backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectedTagSource {
    /// Derived from canonical `AssetMetadata` fields (rating, flag, capture_time, gps, camera, lens, iptc).
    Canonical,
    /// Human-authored or human-confirmed assertion (`tags` or `Human` `typed_tags`).
    Human,
    /// Machine/pipeline auto-generated assertion (`Auto` `typed_tags`).
    Auto,
    /// User-dismissed tombstone (`rejected_tags`).
    Rejected,
}

impl ProjectedTagSource {
    /// Canonical SQLite `source` string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::Human => "human",
            Self::Auto => "auto",
            Self::Rejected => "rejected",
        }
    }

    /// Returns `true` if this row is active (not `Rejected`).
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Rejected)
    }

    /// Checks whether this row matches an optional user [`ProvenanceKind`] filter.
    pub const fn matches_filter(self, filter: Option<ProvenanceKind>) -> bool {
        match filter {
            None => self.is_active(),
            Some(ProvenanceKind::Human) => matches!(self, Self::Human),
            Some(ProvenanceKind::Auto) => matches!(self, Self::Auto),
            Some(ProvenanceKind::Rejected) => matches!(self, Self::Rejected),
        }
    }
}

/// Single materialized `typed_tags` projection row shared identically across `CatalogState` and SQLite.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedTypedTag {
    /// Normalized `(namespace, name)` key.
    pub key: TagKey,
    /// Typed value (`Keyword` empty string placeholder for `Rejected`).
    pub value: TagValue,
    /// Source classification (`canonical`, `human`, `auto`, `rejected`).
    pub source: ProjectedTagSource,
    /// Confidence in `0.0..=1.0` when `source == Auto`.
    pub confidence: Option<f32>,
}

/// Projects canonical [`AssetMetadata`] fields, hierarchical `tags`, explicit `typed_tags`, and
/// `rejected_tags` into a deduplicated list of [`ProjectedTypedTag`] rows.
pub fn project_asset_typed_tags(asset: &Asset) -> Vec<ProjectedTypedTag> {
    let mut map: BTreeMap<TagKey, ProjectedTypedTag> = BTreeMap::new();
    let mut put = |key: TagKey, value: TagValue, source: ProjectedTagSource, conf: Option<f32>| {
        map.insert(
            key.clone(),
            ProjectedTypedTag {
                key,
                value,
                source,
                confidence: conf,
            },
        );
    };

    if let Ok(k) = TagKey::new("cull", "rating") {
        put(
            k,
            TagValue::Number {
                value: f64::from(asset.metadata.rating.as_i8()),
                unit: None,
            },
            ProjectedTagSource::Canonical,
            None,
        );
    }
    if let Ok(k) = TagKey::new("cull", "flag") {
        put(
            k,
            TagValue::Keyword {
                value: asset.metadata.flag.as_str().to_owned(),
            },
            ProjectedTagSource::Canonical,
            None,
        );
    }
    if let Some(ref lbl) = asset.metadata.color_label
        && let Ok(k) = TagKey::new("cull", "label")
    {
        put(
            k,
            TagValue::Keyword {
                value: lbl.canonical_key(),
            },
            ProjectedTagSource::Canonical,
            None,
        );
    }
    let cam_joined = [
        asset.metadata.camera_make.as_deref(),
        asset.metadata.camera_model.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    if !cam_joined.is_empty()
        && let Ok(k) = TagKey::new("exif", "camera")
    {
        put(
            k,
            TagValue::Keyword { value: cam_joined },
            ProjectedTagSource::Canonical,
            None,
        );
    }
    if let Some(ref lens) = asset.metadata.lens
        && let Ok(k) = TagKey::new("exif", "lens")
    {
        put(
            k,
            TagValue::Keyword {
                value: lens.clone(),
            },
            ProjectedTagSource::Canonical,
            None,
        );
    }
    if let Some(ref ct) = asset.metadata.capture_time
        && let Some(utc_ms) = parse_timestamp_utc_ms(ct)
        && let Ok(k) = TagKey::new("time", "captured")
    {
        put(
            k,
            TagValue::Timestamp {
                utc_ms,
                offset_minutes: None,
            },
            ProjectedTagSource::Canonical,
            None,
        );
    }
    if let Some(gps) = asset.metadata.gps
        && let Ok(k) = TagKey::new("geo", "coords")
    {
        put(
            k,
            TagValue::Geo {
                lat: gps.latitude,
                lon: gps.longitude,
                altitude_m: gps.altitude_m,
            },
            ProjectedTagSource::Canonical,
            None,
        );
    }
    for (name, val_opt) in [
        ("city", asset.metadata.iptc.city.as_deref()),
        ("state", asset.metadata.iptc.state.as_deref()),
        ("country", asset.metadata.iptc.country.as_deref()),
        ("country_code", asset.metadata.iptc.country_code.as_deref()),
    ] {
        if let Some(val) = val_opt
            && !val.trim().is_empty()
            && let Ok(k) = TagKey::new("geo", name)
        {
            put(
                k,
                TagValue::Keyword {
                    value: val.trim().to_owned(),
                },
                ProjectedTagSource::Canonical,
                None,
            );
        }
    }

    for tag in &asset.metadata.tags {
        if let Ok(k) = TagKey::new("kw", tag.as_str()) {
            put(
                k,
                TagValue::Keyword {
                    value: tag.as_str().to_owned(),
                },
                ProjectedTagSource::Human,
                None,
            );
        }
    }

    if !asset.metadata.face_regions.is_empty() {
        let mut unnamed_count = 0usize;
        let mut face_count = 0usize;
        let mut seen_human_person = BTreeSet::new();
        for region in &asset.metadata.face_regions {
            if matches!(region.provenance, TagProvenance::Rejected { .. }) {
                continue;
            }
            if matches!(region.kind, RegionKind::Face) {
                face_count += 1;
            }
            let src = match region.provenance {
                TagProvenance::Human { .. } => ProjectedTagSource::Human,
                TagProvenance::Auto { .. } => ProjectedTagSource::Auto,
                TagProvenance::Rejected { .. } => ProjectedTagSource::Rejected,
            };
            let conf = region.provenance.confidence();
            match &region.subject {
                RegionSubject::Named(pid) => {
                    let label = region.display_name.as_deref().unwrap_or(pid.as_str());
                    if let Ok(k) = TagKey::new("person", label) {
                        if src == ProjectedTagSource::Human {
                            seen_human_person.insert(k.clone());
                        }
                        let should_insert =
                            !(src == ProjectedTagSource::Auto && seen_human_person.contains(&k));
                        if should_insert {
                            put(
                                k,
                                TagValue::Keyword {
                                    value: label.to_owned(),
                                },
                                src,
                                conf,
                            );
                        }
                    }
                }
                RegionSubject::Cluster(cid) => {
                    unnamed_count += 1;
                    if let Ok(k) = TagKey::new("person", &format!("cluster:{cid}")) {
                        put(
                            k,
                            TagValue::Keyword {
                                value: format!("cluster:{cid}"),
                            },
                            src,
                            conf,
                        );
                    }
                }
                RegionSubject::Unassigned => {
                    unnamed_count += 1;
                }
            }
        }
        if unnamed_count > 0
            && let Ok(k) = TagKey::new("pass", "unnamed_faces")
        {
            put(
                k,
                TagValue::Number {
                    value: unnamed_count as f64,
                    unit: None,
                },
                ProjectedTagSource::Canonical,
                None,
            );
        }
        if face_count > 0
            && let Ok(k) = TagKey::new("pass", "face_count")
        {
            put(
                k,
                TagValue::Number {
                    value: face_count as f64,
                    unit: None,
                },
                ProjectedTagSource::Canonical,
                None,
            );
        }
    }

    for (key, entry) in &asset.metadata.typed_tags {
        let src = match entry.provenance {
            TagProvenance::Human { .. } => ProjectedTagSource::Human,
            TagProvenance::Auto { .. } => ProjectedTagSource::Auto,
            TagProvenance::Rejected { .. } => ProjectedTagSource::Rejected,
        };
        if src == ProjectedTagSource::Auto
            && map
                .get(key)
                .is_some_and(|cur| cur.source == ProjectedTagSource::Human)
        {
            continue;
        }
        map.insert(
            key.clone(),
            ProjectedTypedTag {
                key: key.clone(),
                value: entry.value.clone(),
                source: src,
                confidence: entry.provenance.confidence(),
            },
        );
    }

    for key in asset.metadata.rejected_tags.keys() {
        if map
            .get(key)
            .is_some_and(|cur| cur.source == ProjectedTagSource::Human)
        {
            continue;
        }
        map.insert(
            key.clone(),
            ProjectedTypedTag {
                key: key.clone(),
                value: TagValue::Keyword {
                    value: key.name().to_owned(),
                },
                source: ProjectedTagSource::Rejected,
                confidence: None,
            },
        );
    }

    map.into_values().collect()
}

/// Computes the great-circle WGS-84 Haversine distance in meters between two `(lat, lon)` points.
pub fn haversine_meters(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_M: f64 = 6_371_000.0;
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let lat1_r = lat1.to_radians();
    let lat2_r = lat2.to_radians();
    let a = (d_lat * 0.5).sin().powi(2) + lat1_r.cos() * lat2_r.cos() * (d_lon * 0.5).sin().powi(2);
    let c = 2.0 * a.sqrt().clamp(0.0, 1.0).asin();
    EARTH_RADIUS_M * c
}

/// Splits search input on non-alphanumeric separators (matching SQLite FTS5 `unicode61`).
///
/// Returns `None` when input is whitespace-only, `Some(Vec::new())` when non-empty input
/// contains no alphanumeric tokens, or `Some(tokens)` otherwise.
pub fn tokenize_search_text(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tokens: Vec<String> = trimmed
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect();
    Some(tokens)
}

/// Composable query predicate for smart collections and unified catalog search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Tokenized free-text match across indexed fields (`FTS5` / tokenized parity).
    TextQuery(String),
    /// Numeric comparison on a typed tag (`exif|iso`, `cull|rating`, `pass|unnamed_faces`, ...).
    NumberCmp {
        /// Target tag key.
        key: TagKey,
        /// Comparison operator.
        op: NumberOp,
        /// Finite threshold value.
        value: f64,
        /// Optional provenance filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceKind>,
    },
    /// Timestamp comparison on a typed tag (`time|captured`, ...).
    TimestampCmp {
        /// Target tag key.
        key: TagKey,
        /// Comparison operator.
        op: NumberOp,
        /// UTC epoch milliseconds.
        utc_ms: i64,
        /// Optional provenance filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceKind>,
    },
    /// Timestamp range on a typed tag (`[start_utc_ms, end_utc_ms]` or `[start, end)`).
    TimestampRange {
        /// Target tag key.
        key: TagKey,
        /// Inclusive start UTC epoch milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_utc_ms: Option<i64>,
        /// End UTC epoch milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_utc_ms: Option<i64>,
        /// Whether `end_utc_ms` is inclusive.
        end_inclusive: bool,
        /// Optional provenance filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceKind>,
    },
    /// Keyword comparison on a typed tag (`geo|country`, `kw|...`, `semantic|...`).
    KeywordMatch {
        /// Target tag key.
        key: TagKey,
        /// Match mode (`Exact`, `Subtree`, `Contains`).
        mode: KeywordMatchMode,
        /// Comparison value.
        value: String,
        /// Optional provenance filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceKind>,
    },
    /// Haversine geographic proximity radius filter.
    GeoRadius {
        /// Center latitude (`-90..=90`).
        lat: f64,
        /// Center longitude (`-180..=180`).
        lon: f64,
        /// Radius in meters (`> 0`).
        radius_meters: f64,
    },
    /// Person match across `person|*` typed tags (`*`, `unassigned`, or name/ID).
    PersonMatch {
        /// Query string (`*`, `unassigned`, or name/ID).
        query: String,
        /// Optional provenance filter (`Human`, `Auto`, `Rejected`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceKind>,
    },
    /// Provenance & confidence filter (`source:human`, `source:auto`, `confidence:<0.75`).
    ProvenanceFilter {
        /// Optional namespace restriction.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        /// Optional provenance kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<ProvenanceKind>,
        /// Optional lower confidence bound.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_confidence: Option<f32>,
        /// Optional upper confidence bound.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_confidence: Option<f32>,
        /// Whether `min_confidence` is inclusive.
        #[serde(default = "default_true")]
        min_inclusive: bool,
        /// Whether `max_confidence` is inclusive.
        #[serde(default = "default_true")]
        max_inclusive: bool,
    },
    /// Matches assets belonging to the named static collection (by name or ID).
    CollectionMatch(String),
    /// Case-insensitive substring match against `endpoint_uri/rel_path`.
    LocationContains(String),
    /// Case-insensitive substring match against `lens`.
    LensContains(String),
    /// Physical replica location count comparison (`copies:>=2`).
    CopiesCmp {
        /// Comparison operator.
        op: NumberOp,
        /// Target location count.
        count: u32,
    },
    /// Structural field presence check (`has:gps`, `has:tags`, ...).
    HasField(AssetFieldKind),
}

const fn default_true() -> bool {
    true
}

impl SmartPredicate {
    /// Evaluates this predicate against a resolved [`Asset`] (without catalog collection lookups).
    pub fn matches(&self, asset: &Asset) -> bool {
        let rows = project_asset_typed_tags(asset);
        self.matches_with_ctx(asset, &rows, &[], &[])
    }

    /// Evaluates this predicate against a resolved [`Asset`] within a full [`CatalogState`],
    /// resolving collection memberships and projected typed tags identically to SQLite.
    pub fn matches_in(&self, asset: &Asset, state: &CatalogState) -> bool {
        let rows = project_asset_typed_tags(asset);
        let mut col_names = Vec::new();
        let mut col_ids = Vec::new();
        for col in state.active_collections() {
            if let CollectionKind::Static { items } = &col.kind
                && items.iter().any(|it| it.asset_id == asset.id)
            {
                col_names.push(col.name);
                col_ids.push(col.id);
            }
        }
        let defs = state.active_location_defs();
        self.matches_with_ctx_and_defs(asset, &rows, &col_names, &col_ids, &defs)
    }

    pub(crate) fn matches_with_ctx(
        &self,
        asset: &Asset,
        rows: &[ProjectedTypedTag],
        col_names: &[String],
        col_ids: &[CollectionId],
    ) -> bool {
        self.matches_with_ctx_and_defs(asset, rows, col_names, col_ids, &BTreeMap::new())
    }

    pub(crate) fn matches_with_ctx_and_defs(
        &self,
        asset: &Asset,
        rows: &[ProjectedTypedTag],
        col_names: &[String],
        col_ids: &[CollectionId],
        defs: &BTreeMap<LocationId, LocationDef>,
    ) -> bool {
        match self {
            Self::And(preds) => preds
                .iter()
                .all(|p| p.matches_with_ctx_and_defs(asset, rows, col_names, col_ids, defs)),
            Self::Or(preds) => preds
                .iter()
                .any(|p| p.matches_with_ctx_and_defs(asset, rows, col_names, col_ids, defs)),
            Self::Not(pred) => !pred.matches_with_ctx_and_defs(asset, rows, col_names, col_ids, defs),
            Self::RatingGte(min) => asset.metadata.rating.as_i8() >= min.as_i8(),
            Self::RatingEq(exact) => asset.metadata.rating == *exact,
            Self::FlagIs(flag) => asset.metadata.flag == *flag,
            Self::ColorLabelIs(label) => asset
                .metadata
                .color_label
                .as_ref()
                .is_some_and(|l| l.canonical_key() == label.canonical_key()),
            Self::HasTag(tag) => {
                let target = tag.as_str();
                asset.metadata.tags.contains(tag)
                    || rows.iter().any(|r| {
                        r.source.is_active()
                            && r.key.namespace() == "kw"
                            && match &r.value {
                                TagValue::Keyword { value } => value.eq_ignore_ascii_case(target),
                                _ => false,
                            }
                    })
            }
            Self::TagSubtree(root) => {
                let needle = root.as_str().to_ascii_lowercase();
                let prefix = format!("{needle}|");
                asset.metadata.tags.iter().any(|t| t.is_in_subtree(root))
                    || rows.iter().any(|r| {
                        r.source.is_active()
                            && r.key.namespace() == "kw"
                            && match &r.value {
                                TagValue::Keyword { value } => {
                                    let low = value.to_ascii_lowercase();
                                    low == needle || low.starts_with(&prefix)
                                }
                                _ => false,
                            }
                    })
            }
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
                let has_present = asset.locations.iter().any(|loc| loc.present)
                    || asset.replicas.iter().any(|r| {
                        r.state.presence.is_available()
                            && defs.get(&r.location_id).is_none_or(LocationDef::is_non_dead)
                    });
                has_present == *want
            }
            Self::TextQuery(raw) => match tokenize_search_text(raw) {
                None => true,
                Some(tokens) if tokens.is_empty() => false,
                Some(tokens) => {
                    let haystack = build_asset_search_haystack(asset, rows, col_names);
                    tokens.iter().all(|tok| haystack.contains(tok))
                }
            },
            Self::NumberCmp {
                key,
                op,
                value,
                provenance,
            } => rows.iter().any(|r| {
                r.key == *key
                    && r.source.matches_filter(*provenance)
                    && matches!(r.value, TagValue::Number { value: v, .. } if op.matches_f64(v, *value))
            }),
            Self::TimestampCmp {
                key,
                op,
                utc_ms,
                provenance,
            } => rows.iter().any(|r| {
                r.key == *key
                    && r.source.matches_filter(*provenance)
                    && matches!(r.value, TagValue::Timestamp { utc_ms: v, .. } if op.matches_i64(v, *utc_ms))
            }),
            Self::TimestampRange {
                key,
                start_utc_ms,
                end_utc_ms,
                end_inclusive,
                provenance,
            } => rows.iter().any(|r| {
                r.key == *key
                    && r.source.matches_filter(*provenance)
                    && match r.value {
                        TagValue::Timestamp { utc_ms, .. } => {
                            let lo_ok = start_utc_ms.is_none_or(|s| utc_ms >= s);
                            let hi_ok = end_utc_ms.is_none_or(|e| {
                                if *end_inclusive {
                                    utc_ms <= e
                                } else {
                                    utc_ms < e
                                }
                            });
                            lo_ok && hi_ok
                        }
                        _ => false,
                    }
            }),
            Self::KeywordMatch {
                key,
                mode,
                value,
                provenance,
            } => {
                let needle = value.to_ascii_lowercase();
                let prefix = format!("{needle}|");
                rows.iter().any(|r| {
                    let key_ok = if key.name() == "*" {
                        r.key.namespace() == key.namespace()
                    } else {
                        r.key == *key
                    };
                    key_ok
                        && r.source.matches_filter(*provenance)
                        && match &r.value {
                            TagValue::Keyword { value: v } => {
                                let low = v.to_ascii_lowercase();
                                match mode {
                                    KeywordMatchMode::Exact => low == needle,
                                    KeywordMatchMode::Subtree => {
                                        low == needle || low.starts_with(&prefix)
                                    }
                                    KeywordMatchMode::Contains => low.contains(&needle),
                                }
                            }
                            _ => false,
                        }
                })
            }
            Self::GeoRadius {
                lat,
                lon,
                radius_meters,
            } => rows.iter().any(|r| {
                r.source.is_active()
                    && matches!(
                        r.value,
                        TagValue::Geo { lat: glat, lon: glon, .. }
                            if haversine_meters(*lat, *lon, glat, glon) <= *radius_meters
                    )
            }),
            Self::PersonMatch { query, provenance } => {
                let is_cluster_key = |name: &str| {
                    name.as_bytes()
                        .get(..8)
                        .is_some_and(|p| p.eq_ignore_ascii_case(b"cluster:"))
                };
                let q = query.trim().to_ascii_lowercase();
                if q == "unassigned" {
                    return rows.iter().any(|r| {
                        r.source.matches_filter(*provenance)
                            && ((r.key.namespace() == "pass"
                                && r.key.name() == "unnamed_faces"
                                && matches!(r.value, TagValue::Number { value, .. } if value > 0.0))
                                || (r.key.namespace() == "person" && is_cluster_key(r.key.name())))
                    });
                }
                rows.iter().any(|r| {
                    if r.key.namespace() != "person" || !r.source.matches_filter(*provenance) {
                        return false;
                    }
                    if q == "*" {
                        return !is_cluster_key(r.key.name());
                    }
                    let key_match = r.key.name().eq_ignore_ascii_case(&q);
                    let val_match = match &r.value {
                        TagValue::Keyword { value } => value.eq_ignore_ascii_case(&q),
                        _ => false,
                    };
                    key_match || val_match
                })
            }
            Self::ProvenanceFilter {
                namespace,
                source,
                min_confidence,
                max_confidence,
                min_inclusive,
                max_inclusive,
            } => rows.iter().any(|r| {
                if let Some(ns) = namespace
                    && r.key.namespace() != ns
                {
                    return false;
                }
                if !r.source.matches_filter(*source) {
                    return false;
                }
                if min_confidence.is_some() || max_confidence.is_some() {
                    let Some(conf) = r.confidence else {
                        return false;
                    };
                    if let Some(min_c) = min_confidence {
                        let ok = if *min_inclusive {
                            conf >= *min_c
                        } else {
                            conf > *min_c
                        };
                        if !ok {
                            return false;
                        }
                    }
                    if let Some(max_c) = max_confidence {
                        let ok = if *max_inclusive {
                            conf <= *max_c
                        } else {
                            conf < *max_c
                        };
                        if !ok {
                            return false;
                        }
                    }
                }
                true
            }),
            Self::CollectionMatch(needle) => {
                let q = needle.trim();
                col_names.iter().any(|c| c.eq_ignore_ascii_case(q))
                    || col_ids.iter().any(|id| id.as_str() == q)
            }
            Self::LocationContains(needle) => {
                let q = needle.to_ascii_lowercase();
                asset.locations.iter().any(|loc| {
                    let full = format!(
                        "{}/{}",
                        loc.endpoint_uri.as_str().trim_end_matches('/'),
                        loc.rel_path.as_str()
                    );
                    full.to_ascii_lowercase().contains(&q)
                })
            }
            Self::LensContains(needle) => {
                let q = needle.to_ascii_lowercase();
                asset
                    .metadata
                    .lens
                    .as_deref()
                    .is_some_and(|l| l.to_ascii_lowercase().contains(&q))
            }
            Self::CopiesCmp { op, count } => {
                let actual =
                    u32::try_from(asset.distinct_non_dead_copy_locations(defs)).unwrap_or(u32::MAX);
                op.matches_u32(actual, *count)
            }
            Self::HasField(field) => match field {
                AssetFieldKind::Gps => rows
                    .iter()
                    .any(|r| r.source.is_active() && matches!(r.value, TagValue::Geo { .. })),
                AssetFieldKind::Regions => rows.iter().any(|r| {
                    r.source.is_active()
                        && (r.key.namespace() == "region"
                            || r.key.namespace() == "person"
                            || (r.key.namespace() == "pass"
                                && r.key.name() == "face_count"
                                && matches!(r.value, TagValue::Number { value, .. } if value > 0.0)))
                }),
                AssetFieldKind::Title => asset
                    .metadata
                    .title
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
                AssetFieldKind::Description => asset
                    .metadata
                    .description
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
                AssetFieldKind::Tags => {
                    !asset.metadata.tags.is_empty()
                        || !asset.metadata.typed_tags.is_empty()
                }
                AssetFieldKind::CaptureTime => {
                    asset.metadata.capture_time.is_some()
                        || rows.iter().any(|r| {
                            r.source.is_active()
                                && r.key.namespace() == "time"
                                && r.key.name() == "captured"
                        })
                }
                AssetFieldKind::Camera => {
                    asset.metadata.camera_make.is_some() || asset.metadata.camera_model.is_some()
                }
                AssetFieldKind::Lens => asset.metadata.lens.is_some(),
                AssetFieldKind::ColorLabel => asset.metadata.color_label.is_some(),
                AssetFieldKind::Location => {
                    !asset.locations.is_empty()
                        || asset.replicas.iter().any(|r| r.state.presence.is_alive())
                }
                AssetFieldKind::PresentLocation => {
                    asset.locations.iter().any(|l| l.present)
                        || asset.replicas.iter().any(|r| {
                            r.state.presence.is_available()
                                && defs.get(&r.location_id).is_none_or(LocationDef::is_non_dead)
                        })
                }
                AssetFieldKind::Named(k) => {
                    rows.iter().any(|r| r.source.is_active() && r.key == *k)
                }
            },
        }
    }

    /// Validates nested predicate depth and string/numeric bounds.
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
            Self::CameraContains(s)
            | Self::EndpointPrefix(s)
            | Self::CollectionMatch(s)
            | Self::LocationContains(s)
            | Self::LensContains(s) => {
                check_clean_text("smart_query.pattern", s, 256)?;
            }
            Self::TextQuery(s) if s.len() > 512 || s.chars().any(char::is_control) => {
                return Err(CatalogError::invalid_field(
                    "smart_query.text",
                    "must be <= 512 bytes without control characters",
                ));
            }
            Self::TextQuery(_) => {}
            Self::NumberCmp { value, .. } => check_finite("smart_query.number", *value)?,
            Self::KeywordMatch { value, .. } | Self::PersonMatch { query: value, .. } => {
                check_clean_text("smart_query.value", value, 512)?;
            }
            Self::GeoRadius {
                lat,
                lon,
                radius_meters,
            } => {
                check_finite("smart_query.geo.lat", *lat)?;
                check_finite("smart_query.geo.lon", *lon)?;
                check_finite("smart_query.geo.radius_meters", *radius_meters)?;
                if !(-90.0..=90.0).contains(lat) || !(-180.0..=180.0).contains(lon) {
                    return Err(CatalogError::invalid_field(
                        "smart_query.geo",
                        "coordinates out of WGS-84 range",
                    ));
                }
                if *radius_meters <= 0.0 {
                    return Err(CatalogError::invalid_field(
                        "smart_query.geo.radius_meters",
                        "must be positive",
                    ));
                }
            }
            Self::ProvenanceFilter {
                min_confidence,
                max_confidence,
                ..
            } => {
                for c in [min_confidence, max_confidence].into_iter().flatten() {
                    if !c.is_finite() || !(0.0..=1.0).contains(c) {
                        return Err(CatalogError::invalid_field(
                            "smart_query.confidence",
                            "must be finite in 0.0..=1.0",
                        ));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Parses a Mudroom Search DSL query string into a [`SmartPredicate`].
    pub fn parse_dsl(input: &str) -> Result<Option<Self>> {
        let parsed = mudroom_core::parse_query(input)
            .map_err(|e| CatalogError::invalid_field("search_query", e.format_with_input(input)))?;
        Self::from_parsed_query(&parsed)
    }

    /// Compiles a parsed [`mudroom_core::ParsedQuery`] AST into an executable [`SmartPredicate`].
    pub fn from_parsed_query(parsed: &mudroom_core::ParsedQuery) -> Result<Option<Self>> {
        match parsed.root.as_ref() {
            None => Ok(None),
            Some(expr) => {
                let pred = Self::from_query_expr(expr)?;
                pred.validate()?;
                Ok(Some(pred))
            }
        }
    }

    /// Compiles a [`mudroom_core::QueryExpr`] node into a [`SmartPredicate`].
    pub fn from_query_expr(expr: &mudroom_core::QueryExpr) -> Result<Self> {
        use mudroom_core::QueryExpr;
        match expr {
            QueryExpr::And(items) => Ok(Self::And(
                items
                    .iter()
                    .map(Self::from_query_expr)
                    .collect::<Result<Vec<_>>>()?,
            )),
            QueryExpr::Or(items) => Ok(Self::Or(
                items
                    .iter()
                    .map(Self::from_query_expr)
                    .collect::<Result<Vec<_>>>()?,
            )),
            QueryExpr::Not(inner) => Ok(Self::Not(Box::new(Self::from_query_expr(inner)?))),
            QueryExpr::Term(term) => Self::from_query_term(term),
        }
    }

    /// Compiles a leaf [`mudroom_core::QueryTerm`] into a [`SmartPredicate`].
    pub fn from_query_term(term: &mudroom_core::QueryTerm) -> Result<Self> {
        use mudroom_core::{CmpOp, FieldPresence, ProvenanceQual, QueryTerm};
        let map_op = |op: CmpOp| -> NumberOp {
            match op {
                CmpOp::Lt => NumberOp::Lt,
                CmpOp::Lte => NumberOp::Lte,
                CmpOp::Eq => NumberOp::Eq,
                CmpOp::Neq => NumberOp::Neq,
                CmpOp::Gte => NumberOp::Gte,
                CmpOp::Gt => NumberOp::Gt,
            }
        };
        let map_prov = |p: ProvenanceQual| -> ProvenanceKind {
            match p {
                ProvenanceQual::Human => ProvenanceKind::Human,
                ProvenanceQual::Auto => ProvenanceKind::Auto,
                ProvenanceQual::Rejected => ProvenanceKind::Rejected,
            }
        };
        let rating_cmp_pred =
            |op: CmpOp, value: i8, prov: Option<ProvenanceQual>| -> Result<Self> {
                let r = Rating::new(value)?;
                if prov.is_none() {
                    match op {
                        CmpOp::Eq => return Ok(Self::RatingEq(r)),
                        CmpOp::Gte => return Ok(Self::RatingGte(r)),
                        _ => {}
                    }
                }
                Ok(Self::NumberCmp {
                    key: TagKey::new("cull", "rating")?,
                    op: map_op(op),
                    value: f64::from(r.as_i8()),
                    provenance: prov.map(map_prov),
                })
            };

        match term {
            QueryTerm::Text { text, .. } => Ok(Self::TextQuery(text.clone())),
            QueryTerm::Tag {
                path,
                subtree,
                provenance,
            } => {
                let tp = TagPath::parse(path)?;
                if let Some(p) = provenance {
                    Ok(Self::KeywordMatch {
                        key: TagKey::new("kw", "*")?,
                        mode: if *subtree {
                            KeywordMatchMode::Subtree
                        } else {
                            KeywordMatchMode::Exact
                        },
                        value: tp.as_str().to_owned(),
                        provenance: Some(map_prov(*p)),
                    })
                } else if *subtree {
                    Ok(Self::TagSubtree(tp))
                } else {
                    Ok(Self::HasTag(tp))
                }
            }
            QueryTerm::Person { query, provenance } => Ok(Self::PersonMatch {
                query: query.clone(),
                provenance: provenance.map(map_prov),
            }),
            QueryTerm::RatingCmp {
                op,
                value,
                provenance,
            } => rating_cmp_pred(*op, *value, *provenance),
            QueryTerm::RatingRange {
                min,
                max,
                end_inclusive,
                provenance,
            } => {
                let lo = rating_cmp_pred(CmpOp::Gte, *min, *provenance)?;
                let hi_op = if *end_inclusive {
                    CmpOp::Lte
                } else {
                    CmpOp::Lt
                };
                let hi = rating_cmp_pred(hi_op, *max, *provenance)?;
                Ok(Self::And(vec![lo, hi]))
            }
            QueryTerm::FlagCmp {
                op,
                value,
                provenance,
            } => {
                let base = if value == "any" {
                    if let Some(p) = provenance {
                        Self::Or(vec![
                            Self::KeywordMatch {
                                key: TagKey::new("cull", "flag")?,
                                mode: KeywordMatchMode::Exact,
                                value: "pick".to_owned(),
                                provenance: Some(map_prov(*p)),
                            },
                            Self::KeywordMatch {
                                key: TagKey::new("cull", "flag")?,
                                mode: KeywordMatchMode::Exact,
                                value: "reject".to_owned(),
                                provenance: Some(map_prov(*p)),
                            },
                        ])
                    } else {
                        Self::Not(Box::new(Self::FlagIs(Flag::None)))
                    }
                } else {
                    let f = Flag::from_str(value)?;
                    if let Some(p) = provenance {
                        Self::KeywordMatch {
                            key: TagKey::new("cull", "flag")?,
                            mode: KeywordMatchMode::Exact,
                            value: f.as_str().to_owned(),
                            provenance: Some(map_prov(*p)),
                        }
                    } else {
                        Self::FlagIs(f)
                    }
                };
                Ok(if *op == CmpOp::Neq {
                    Self::Not(Box::new(base))
                } else {
                    base
                })
            }
            QueryTerm::ColorCmp {
                op,
                value,
                provenance,
            } => {
                let lbl = ColorLabel::parse(value)?;
                let base = if let Some(p) = provenance {
                    Self::KeywordMatch {
                        key: TagKey::new("cull", "label")?,
                        mode: KeywordMatchMode::Exact,
                        value: lbl.canonical_key(),
                        provenance: Some(map_prov(*p)),
                    }
                } else {
                    Self::ColorLabelIs(lbl)
                };
                Ok(if *op == CmpOp::Neq {
                    Self::Not(Box::new(base))
                } else {
                    base
                })
            }
            QueryTerm::Camera { text, provenance } => {
                if let Some(p) = provenance {
                    Ok(Self::KeywordMatch {
                        key: TagKey::new("exif", "camera")?,
                        mode: KeywordMatchMode::Contains,
                        value: text.clone(),
                        provenance: Some(map_prov(*p)),
                    })
                } else {
                    Ok(Self::CameraContains(text.clone()))
                }
            }
            QueryTerm::Lens { text, provenance } => {
                if let Some(p) = provenance {
                    Ok(Self::KeywordMatch {
                        key: TagKey::new("exif", "lens")?,
                        mode: KeywordMatchMode::Contains,
                        value: text.clone(),
                        provenance: Some(map_prov(*p)),
                    })
                } else {
                    Ok(Self::LensContains(text.clone()))
                }
            }
            QueryTerm::Collection { name } => Ok(Self::CollectionMatch(name.clone())),
            QueryTerm::Location { pattern } => {
                if pattern.contains("://") {
                    Ok(Self::EndpointPrefix(pattern.clone()))
                } else {
                    Ok(Self::LocationContains(pattern.clone()))
                }
            }
            QueryTerm::CopiesCmp { op, count } => Ok(Self::CopiesCmp {
                op: map_op(*op),
                count: *count,
            }),
            QueryTerm::CopiesRange {
                min,
                max,
                end_inclusive,
            } => Ok(Self::And(vec![
                Self::CopiesCmp {
                    op: NumberOp::Gte,
                    count: *min,
                },
                Self::CopiesCmp {
                    op: if *end_inclusive {
                        NumberOp::Lte
                    } else {
                        NumberOp::Lt
                    },
                    count: *max,
                },
            ])),
            QueryTerm::Online(want) => Ok(Self::HasPresentLocation(*want)),
            QueryTerm::Near {
                lat,
                lon,
                radius_meters,
            } => Ok(Self::GeoRadius {
                lat: *lat,
                lon: *lon,
                radius_meters: *radius_meters,
            }),
            QueryTerm::Source { namespace, kind } => Ok(Self::ProvenanceFilter {
                namespace: namespace.clone(),
                source: Some(map_prov(*kind)),
                min_confidence: None,
                max_confidence: None,
                min_inclusive: true,
                max_inclusive: true,
            }),
            QueryTerm::ConfidenceCmp { op, value } => match op {
                CmpOp::Lt => Ok(Self::ProvenanceFilter {
                    namespace: None,
                    source: None,
                    min_confidence: None,
                    max_confidence: Some(*value),
                    min_inclusive: true,
                    max_inclusive: false,
                }),
                CmpOp::Lte => Ok(Self::ProvenanceFilter {
                    namespace: None,
                    source: None,
                    min_confidence: None,
                    max_confidence: Some(*value),
                    min_inclusive: true,
                    max_inclusive: true,
                }),
                CmpOp::Gt => Ok(Self::ProvenanceFilter {
                    namespace: None,
                    source: None,
                    min_confidence: Some(*value),
                    max_confidence: None,
                    min_inclusive: false,
                    max_inclusive: true,
                }),
                CmpOp::Gte => Ok(Self::ProvenanceFilter {
                    namespace: None,
                    source: None,
                    min_confidence: Some(*value),
                    max_confidence: None,
                    min_inclusive: true,
                    max_inclusive: true,
                }),
                CmpOp::Eq => Ok(Self::ProvenanceFilter {
                    namespace: None,
                    source: None,
                    min_confidence: Some(*value),
                    max_confidence: Some(*value),
                    min_inclusive: true,
                    max_inclusive: true,
                }),
                CmpOp::Neq => Ok(Self::Not(Box::new(Self::ProvenanceFilter {
                    namespace: None,
                    source: None,
                    min_confidence: Some(*value),
                    max_confidence: Some(*value),
                    min_inclusive: true,
                    max_inclusive: true,
                }))),
            },
            QueryTerm::ConfidenceRange {
                min,
                max,
                end_inclusive,
            } => Ok(Self::ProvenanceFilter {
                namespace: None,
                source: None,
                min_confidence: Some(*min),
                max_confidence: Some(*max),
                min_inclusive: true,
                max_inclusive: *end_inclusive,
            }),
            QueryTerm::HasField { field, present } => {
                let kind = match field {
                    FieldPresence::Gps => AssetFieldKind::Gps,
                    FieldPresence::Regions => AssetFieldKind::Regions,
                    FieldPresence::Title => AssetFieldKind::Title,
                    FieldPresence::Description => AssetFieldKind::Description,
                    FieldPresence::Tags => AssetFieldKind::Tags,
                    FieldPresence::CaptureTime => AssetFieldKind::CaptureTime,
                    FieldPresence::Camera => AssetFieldKind::Camera,
                    FieldPresence::Lens => AssetFieldKind::Lens,
                    FieldPresence::ColorLabel => AssetFieldKind::ColorLabel,
                    FieldPresence::Location => AssetFieldKind::Location,
                    FieldPresence::PresentLocation => AssetFieldKind::PresentLocation,
                    FieldPresence::Named(k) => AssetFieldKind::Named(TagKey::parse_user(k)?),
                };
                let base = Self::HasField(kind);
                Ok(if *present {
                    base
                } else {
                    Self::Not(Box::new(base))
                })
            }
            QueryTerm::TypedNumberCmp {
                namespace,
                name,
                op,
                value,
                provenance,
            } => Ok(Self::NumberCmp {
                key: TagKey::new(namespace, name)?,
                op: map_op(*op),
                value: *value,
                provenance: provenance.map(map_prov),
            }),
            QueryTerm::TypedNumberRange {
                namespace,
                name,
                min,
                max,
                end_inclusive,
                provenance,
            } => {
                let key = TagKey::new(namespace, name)?;
                let prov = provenance.map(map_prov);
                Ok(Self::And(vec![
                    Self::NumberCmp {
                        key: key.clone(),
                        op: NumberOp::Gte,
                        value: *min,
                        provenance: prov,
                    },
                    Self::NumberCmp {
                        key,
                        op: if *end_inclusive {
                            NumberOp::Lte
                        } else {
                            NumberOp::Lt
                        },
                        value: *max,
                        provenance: prov,
                    },
                ]))
            }
            QueryTerm::TypedTimestampCmp {
                namespace,
                name,
                op,
                utc_ms,
                provenance,
            } => Ok(Self::TimestampCmp {
                key: TagKey::new(namespace, name)?,
                op: map_op(*op),
                utc_ms: *utc_ms,
                provenance: provenance.map(map_prov),
            }),
            QueryTerm::TypedTimestampRange {
                namespace,
                name,
                start_utc_ms,
                end_utc_ms,
                end_inclusive,
                provenance,
            } => Ok(Self::TimestampRange {
                key: TagKey::new(namespace, name)?,
                start_utc_ms: *start_utc_ms,
                end_utc_ms: *end_utc_ms,
                end_inclusive: *end_inclusive,
                provenance: provenance.map(map_prov),
            }),
            QueryTerm::TypedKeyword {
                namespace,
                name,
                op,
                value,
                subtree,
                provenance,
            } => {
                let base = Self::KeywordMatch {
                    key: TagKey::new(namespace, name)?,
                    mode: if *subtree {
                        KeywordMatchMode::Subtree
                    } else {
                        KeywordMatchMode::Exact
                    },
                    value: value.clone(),
                    provenance: provenance.map(map_prov),
                };
                Ok(if *op == CmpOp::Neq {
                    Self::Not(Box::new(base))
                } else {
                    base
                })
            }
        }
    }
}

pub(crate) fn build_asset_search_haystack(
    asset: &Asset,
    rows: &[ProjectedTypedTag],
    col_names: &[String],
) -> String {
    let mut filenames_set = BTreeSet::new();
    let mut locations = Vec::new();
    for loc in &asset.locations {
        let rel = loc.rel_path.as_str();
        if let Some(fname) = rel.rsplit('/').next().filter(|s| !s.is_empty()) {
            filenames_set.insert(fname.to_owned());
        }
        filenames_set.insert(rel.to_owned());
        locations.push(format!(
            "{}/{}",
            loc.endpoint_uri.as_str().trim_end_matches('/'),
            rel
        ));
    }
    let filenames: Vec<String> = filenames_set.into_iter().collect();
    let mut tag_terms: Vec<String> = asset
        .metadata
        .tags
        .iter()
        .map(|t| t.as_str().replace('|', " "))
        .collect();
    for r in rows {
        if r.source.is_active()
            && matches!(r.key.namespace(), "kw" | "person" | "geo" | "semantic")
            && let TagValue::Keyword { value } = &r.value
        {
            tag_terms.push(value.replace('|', " "));
        }
    }
    [
        asset.id.to_hex(),
        filenames.join(" "),
        asset.metadata.title.clone().unwrap_or_default(),
        asset.metadata.description.clone().unwrap_or_default(),
        tag_terms.join(" "),
        col_names.join(" "),
        locations.join(" "),
        asset.metadata.camera_make.clone().unwrap_or_default(),
        asset.metadata.camera_model.clone().unwrap_or_default(),
        asset.metadata.lens.clone().unwrap_or_default(),
    ]
    .join(" ")
    .to_lowercase()
}

/// Collection payload kind (`Static`, `Smart`, or `Container`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// Identifier grouping a multi-asset CRDT edit batch (`"b_..."`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BatchId(String);

impl BatchId {
    /// Validates a batch identifier (`1..=128` ASCII `[A-Za-z0-9._:-]`).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return Err(CatalogError::invalid_field(
                "batch_id",
                "must be 1..=128 bytes",
            ));
        }
        if !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
        {
            return Err(CatalogError::invalid_field(
                "batch_id",
                "must contain only ASCII [A-Za-z0-9._:-]",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Deterministically derives a unique batch ID from an HLC-ordered wall time and command tag.
    pub fn generate(actor_id: &ActorId, wall_ms: i64, logical: u32, nonce: &str) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(b"mudroom-batch-id-v1:");
        h.update(actor_id.as_str().as_bytes());
        h.update(&wall_ms.to_le_bytes());
        h.update(&logical.to_le_bytes());
        h.update(nonce.as_bytes());
        let hex = h.finalize().to_hex();
        Self(format!("b_{wall_ms}_{}", &hex.as_str()[..12]))
    }

    /// Returns the batch identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(BatchId, BatchId::parse);

/// Stable identifier for a staged proposal (`"prop_<16hex>"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProposalId(String);

impl ProposalId {
    /// Validates a proposal identifier (`"prop_<16hex>"`).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        let Some(hex) = trimmed.strip_prefix("prop_") else {
            return Err(CatalogError::invalid_field(
                "proposal_id",
                "must start with 'prop_' followed by 16 hex digits",
            ));
        };
        if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CatalogError::invalid_field(
                "proposal_id",
                "must be 'prop_' followed by 16 ASCII hex digits",
            ));
        }
        Ok(Self(format!("prop_{}", hex.to_ascii_lowercase())))
    }

    /// Deterministically generates a [`ProposalId`] from `(actor_id, wall_ms, nonce)`.
    pub fn generate(actor_id: &ActorId, wall_ms: i64, nonce: &str) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(b"mudroom-proposal-id-v1:");
        h.update(actor_id.as_str().as_bytes());
        h.update(&wall_ms.to_le_bytes());
        h.update(nonce.as_bytes());
        let hex = h.finalize().to_hex();
        Self(format!("prop_{}", &hex.as_str()[..16]))
    }

    /// Deterministically generates a [`ProposalId`] from a seed string.
    pub fn from_seed(seed: &str) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(b"mudroom-proposal-id-seed-v1:");
        h.update(seed.as_bytes());
        let hex = h.finalize().to_hex();
        Self(format!("prop_{}", &hex.as_str()[..16]))
    }

    /// Returns the canonical `"prop_<16hex>"` string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(ProposalId, ProposalId::parse);

/// Pre-batch state of a single `(asset_id, variant_id)` captured for atomic `undo-batch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchPriorVariant {
    /// Target asset ID.
    pub asset_id: AssetId,
    /// Target variant ID.
    pub variant_id: VariantId,
    /// Exact pre-batch variant state (`None` if the variant did not exist before the batch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<Variant>,
    /// Pre-batch winning HLC revision for causal conflict-aware `undo_batch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_rev: Option<HlcTimestamp>,
    /// Emitted HLC revision for causal conflict-aware `undo_batch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_rev: Option<HlcTimestamp>,
}

impl BatchPriorVariant {
    /// Validates nested variant state if present.
    pub fn validate(&self) -> Result<()> {
        if let Some(v) = &self.prior {
            v.validate()?;
        }
        Ok(())
    }
}

/// Pre-batch value of a single non-variant register on an asset (or static collection item).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PriorAssetFieldValue {
    /// Prior `rating` register (`None` when previously unset).
    Rating {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior: Option<Rating>,
    },
    /// Prior `flag` register (`None` when previously unset).
    Flag {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior: Option<Flag>,
    },
    /// Prior `color_label` register.
    ColorLabel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior: Option<ColorLabel>,
    },
    /// Prior `title` register.
    Title {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior: Option<String>,
    },
    /// Prior `description` register.
    Description {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior: Option<String>,
    },
    /// Prior hierarchical tag membership (`true` = was present, `false` = absent/removed).
    Tag { tag: TagPath, prior_present: bool },
    /// Prior typed tag state across `auto_reg` and `human_reg`.
    TypedTag {
        key: TagKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_active: Option<Box<TypedTagEntry>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_rejected: Option<Box<TagProvenance>>,
        #[serde(default)]
        touched_human: bool,
        #[serde(default)]
        touched_auto: bool,
    },
    /// Prior membership in a static collection (`None` = not present).
    CollectionItem {
        collection_id: CollectionId,
        variant_id: VariantId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_order_key: Option<f64>,
    },
}

impl PriorAssetFieldValue {
    /// Validates nested values.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Title { prior: Some(t) } => check_clean_text("prior.title", t, 4096),
            Self::Description { prior: Some(d) } => {
                if d.len() > 65536 || d.contains('\0') {
                    return Err(CatalogError::invalid_field(
                        "prior.description",
                        "exceeds 65536 bytes or contains NUL",
                    ));
                }
                Ok(())
            }
            Self::TypedTag {
                prior_active,
                prior_rejected,
                ..
            } => {
                if let Some(entry) = prior_active {
                    entry.validate()?;
                }
                if let Some(prov) = prior_rejected {
                    prov.validate()?;
                }
                Ok(())
            }
            Self::CollectionItem {
                prior_order_key: Some(ok),
                ..
            } => check_finite("prior.order_key", *ok),
            _ => Ok(()),
        }
    }
}

/// Pre-batch state of a single asset metadata/tag/collection-item register for generalized `undo_batch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchPriorAssetField {
    /// Target asset ID.
    pub asset_id: AssetId,
    /// Pre-batch register kind and value.
    pub value: PriorAssetFieldValue,
    /// Pre-batch HLC revision (`None` when previously absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_rev: Option<HlcTimestamp>,
    /// Emitted HLC revision written by this batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_rev: Option<HlcTimestamp>,
}

impl BatchPriorAssetField {
    /// Validates nested prior state.
    pub fn validate(&self) -> Result<()> {
        self.value.validate()
    }
}

/// Pre-batch collection metadata snapshot for `UpsertCollection` undo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriorCollectionState {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<CollectionId>,
    pub role: CollectionRole,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_query: Option<SmartPredicate>,
}

impl PriorCollectionState {
    pub fn validate(&self) -> Result<()> {
        check_clean_text("prior_collection.name", &self.name, 512)?;
        if let Some(q) = &self.smart_query {
            q.validate()?;
        }
        Ok(())
    }
}

/// Pre-batch state of a collection node captured for generalized `undo_batch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchPriorCollection {
    /// Collection ID.
    pub collection_id: CollectionId,
    /// Exact pre-batch collection metadata (`None` if the collection did not exist or was deleted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<PriorCollectionState>,
    /// Pre-batch max HLC revision across collection metadata registers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_rev: Option<HlcTimestamp>,
    /// Emitted HLC revision written by this batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_rev: Option<HlcTimestamp>,
}

impl BatchPriorCollection {
    pub fn validate(&self) -> Result<()> {
        if let Some(p) = &self.prior {
            p.validate()?;
        }
        Ok(())
    }
}

/// Pre-batch state of a [`WorkspaceDoc`] captured for generalized `undo_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPriorWorkspaceDoc {
    /// Document namespace.
    pub namespace: String,
    /// Document ID within `namespace`.
    pub doc_id: String,
    /// Exact pre-batch document (`None` if absent or tombstoned before the batch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<WorkspaceDoc>,
    /// Pre-batch max HLC revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_rev: Option<HlcTimestamp>,
    /// Emitted HLC revision written by this batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_rev: Option<HlcTimestamp>,
}

impl BatchPriorWorkspaceDoc {
    pub fn validate(&self) -> Result<()> {
        mudroom_core::WorkspaceDocKey::new(self.namespace.clone(), self.doc_id.clone())
            .map_err(|e| CatalogError::invalid_field("prior_workspace_doc", e.to_string()))?;
        if let Some(doc) = &self.prior {
            doc.validate()
                .map_err(|e| CatalogError::invalid_field("prior_workspace_doc", e.to_string()))?;
        }
        Ok(())
    }
}

/// Audit metadata and prior-state snapshot for a CRDT edit batch (`CatalogOp::RecordBatchMeta`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchMeta {
    /// Unique batch ID.
    pub batch_id: BatchId,
    /// Acting device/user.
    pub actor_id: ActorId,
    /// Creation timestamp (UTC unix ms).
    pub created_wall_ms: i64,
    /// Command invocation summary.
    pub command: String,
    /// Optional Search DSL query string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Target variant selector if uniform.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_variant: Option<String>,
    /// Set when this batch is an undo compensating an earlier batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_batch_id: Option<BatchId>,
    /// Number of targets mutated by this batch.
    pub target_count: usize,
    /// Pre-batch per-variant state for O(batch_size) conflict-aware `undo-batch`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_variants: Vec<BatchPriorVariant>,
    /// Pre-batch asset metadata, tag, typed-tag, and collection-item states.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_asset_fields: Vec<BatchPriorAssetField>,
    /// Pre-batch collection definitions (`UpsertCollection`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_collections: Vec<BatchPriorCollection>,
    /// Pre-batch workspace documents (`UpsertWorkspaceDoc` / `RemoveWorkspaceDoc`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_workspace_docs: Vec<BatchPriorWorkspaceDoc>,
    /// Optional staged proposal ID that produced this batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<ProposalId>,
}

impl BatchMeta {
    /// Validates batch metadata fields and nested prior states.
    pub fn validate(&self) -> Result<()> {
        check_clean_text("batch_meta.command", &self.command, 2048)?;
        if let Some(q) = &self.query {
            check_clean_text("batch_meta.query", q, 2048)?;
        }
        if let Some(tv) = &self.target_variant {
            check_clean_text("batch_meta.target_variant", tv, 128)?;
        }
        for pv in &self.prior_variants {
            pv.validate()?;
        }
        for pf in &self.prior_asset_fields {
            pf.validate()?;
        }
        for pc in &self.prior_collections {
            pc.validate()?;
        }
        for pw in &self.prior_workspace_docs {
            pw.validate()?;
        }
        Ok(())
    }
}

/// Stable identifier for a named person entity (`"p_..."`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PersonId(String);

impl PersonId {
    /// Validates a person identifier (`1..=128` bytes, no slashes or control chars).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        check_clean_text("person_id", trimmed, 128)?;
        if trimmed.contains(['/', '\\']) {
            return Err(CatalogError::invalid_field(
                "person_id",
                "must not contain slashes",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Deterministically generates a [`PersonId`] from a seed string.
    pub fn from_seed(seed: &str) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(b"mudroom-person-id-v1:");
        h.update(seed.as_bytes());
        let hex = h.finalize().to_hex();
        Self(format!("p_{}", &hex.as_str()[..16]))
    }

    /// Returns the person identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(PersonId, PersonId::parse);

/// Stable identifier for an unnamed automatic face cluster (`"c_..."`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClusterId(String);

impl ClusterId {
    /// Validates a cluster identifier (`1..=128` bytes, no slashes or control chars).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        check_clean_text("cluster_id", trimmed, 128)?;
        if trimmed.contains(['/', '\\']) {
            return Err(CatalogError::invalid_field(
                "cluster_id",
                "must not contain slashes",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Returns the cluster identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(ClusterId, ClusterId::parse);

/// Stable identifier for a face/subject region on an asset (`"r_..."`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RegionId(String);

impl RegionId {
    /// Validates a region identifier (`1..=128` bytes, no slashes or control chars).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        check_clean_text("region_id", trimmed, 128)?;
        if trimmed.contains(['/', '\\']) {
            return Err(CatalogError::invalid_field(
                "region_id",
                "must not contain slashes",
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Returns the region identifier string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
validated_str_newtype!(RegionId, RegionId::parse);

/// Normalized `[x, y, w, h]` region bounding box in oriented display space (`[0.0, 1.0]`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RegionRect {
    /// Normalized left edge in `[0.0, 1.0)`.
    pub x: f32,
    /// Normalized top edge in `[0.0, 1.0)`.
    pub y: f32,
    /// Normalized width in `(0.0, 1.0]`.
    pub w: f32,
    /// Normalized height in `(0.0, 1.0]`.
    pub h: f32,
}

impl RegionRect {
    /// Tolerance for floating-point edge clamping (`1e-5` per `specs/people-search.md` §2.1).
    pub const EDGE_EPS: f32 = 1e-5;

    /// Constructs and validates a normalized [`RegionRect`].
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Result<Self> {
        let rect = Self { x, y, w, h };
        rect.validate()?;
        Ok(rect)
    }

    /// Validates finiteness and `[0.0, 1.0]` normalized bounds.
    pub fn validate(&self) -> Result<()> {
        if !self.x.is_finite() || !self.y.is_finite() || !self.w.is_finite() || !self.h.is_finite()
        {
            return Err(CatalogError::invalid_field(
                "region_rect",
                "coordinates must be finite",
            ));
        }
        if self.x < 0.0 || self.x >= 1.0 || self.y < 0.0 || self.y >= 1.0 {
            return Err(CatalogError::invalid_field(
                "region_rect",
                format!("origin ({}, {}) must be in [0.0, 1.0)", self.x, self.y),
            ));
        }
        if self.w <= 0.0 || self.h <= 0.0 {
            return Err(CatalogError::invalid_field(
                "region_rect",
                format!("dimensions ({}, {}) must be > 0", self.w, self.h),
            ));
        }
        if self.x + self.w > 1.0 + Self::EDGE_EPS || self.y + self.h > 1.0 + Self::EDGE_EPS {
            return Err(CatalogError::invalid_field(
                "region_rect",
                format!(
                    "extent ({}, {}) exceeds 1.0",
                    self.x + self.w,
                    self.y + self.h
                ),
            ));
        }
        Ok(())
    }

    /// Computes intersection-over-union (`IoU`) against `other` in `[0.0, 1.0]`.
    pub fn iou(&self, other: &Self) -> f32 {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = (self.x + self.w).min(other.x + other.w);
        let y2 = (self.y + self.h).min(other.y + other.h);
        let iw = (x2 - x1).max(0.0);
        let ih = (y2 - y1).max(0.0);
        let inter = iw * ih;
        if inter <= 0.0 {
            return 0.0;
        }
        let area_a = (self.w * self.h).max(0.0);
        let area_b = (other.w * other.h).max(0.0);
        let union = area_a + area_b - inter;
        if union <= 0.0 {
            0.0
        } else {
            (inter / union).clamp(0.0, 1.0)
        }
    }

    /// Converts top-left `[x, y, w, h]` to MWG center-based `(stArea:x, stArea:y, stArea:w, stArea:h)`.
    pub fn to_mwg_area(&self) -> (f32, f32, f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5, self.w, self.h)
    }

    /// Converts MWG center-based `(stArea:x, stArea:y, stArea:w, stArea:h)` to top-left [`RegionRect`].
    pub fn from_mwg_area(cx: f32, cy: f32, w: f32, h: f32) -> Result<Self> {
        if !cx.is_finite() || !cy.is_finite() || !w.is_finite() || !h.is_finite() {
            return Err(CatalogError::invalid_field(
                "mwg_rs:Area",
                "area coordinates must be finite",
            ));
        }
        let x = (cx - w * 0.5).clamp(0.0, 1.0 - f32::EPSILON);
        let y = (cy - h * 0.5).clamp(0.0, 1.0 - f32::EPSILON);
        let cw = w.min(1.0 - x);
        let ch = h.min(1.0 - y);
        Self::new(x, y, cw, ch)
    }
}

/// MWG region type (`Face`, `Pet`, `Focus`, `BarCode`, or `Custom`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionKind {
    /// Human face region (`mwg-rs:Type = "Face"`).
    #[default]
    Face,
    /// Pet face/body region (`mwg-rs:Type = "Pet"`).
    Pet,
    /// Camera autofocus point region (`mwg-rs:Type = "Focus"`).
    Focus,
    /// Barcode region (`mwg-rs:Type = "BarCode"`).
    BarCode,
    /// Other custom region type string.
    Custom(String),
}

impl RegionKind {
    /// Returns the canonical MWG `mwg-rs:Type` string.
    pub fn as_mwg_str(&self) -> &str {
        match self {
            Self::Face => "Face",
            Self::Pet => "Pet",
            Self::Focus => "Focus",
            Self::BarCode => "BarCode",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Parses an `mwg-rs:Type` string into [`RegionKind`].
    pub fn from_mwg_str(raw: &str) -> Self {
        match raw.trim() {
            "Face" | "face" | "" => Self::Face,
            "Pet" | "pet" => Self::Pet,
            "Focus" | "focus" => Self::Focus,
            "BarCode" | "barcode" => Self::BarCode,
            other => Self::Custom(other.to_owned()),
        }
    }
}

/// Subject identity bound to a [`FaceRegion`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum RegionSubject {
    /// Assigned to a canonical named person entity.
    Named(PersonId),
    /// Assigned to an unnamed automatic cluster.
    Cluster(ClusterId),
    /// Region box with no assigned person or cluster yet.
    #[default]
    Unassigned,
}

/// Detected or human-drawn face/subject region on an asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaceRegion {
    /// Stable region identifier.
    pub id: RegionId,
    /// Normalized `[x, y, w, h]` rectangle in oriented display space.
    pub rect: RegionRect,
    /// Region kind (`Face` default).
    #[serde(default)]
    pub kind: RegionKind,
    /// Assigned person or cluster subject.
    #[serde(default)]
    pub subject: RegionSubject,
    /// Optional human-readable display name cached at export/import time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Explicit provenance (`Human`, `Auto`, or `Rejected`).
    pub provenance: TagProvenance,
    /// Optional 5-point eyes/nose/mouth normalized landmarks `[x0, y0, ..., x4, y4]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector_landmarks: Option<[f32; 10]>,
}

impl FaceRegion {
    /// Validates region rectangle, subject text, provenance, and optional landmarks.
    pub fn validate(&self) -> Result<()> {
        self.rect.validate()?;
        self.provenance.validate()?;
        if let Some(name) = &self.display_name {
            check_clean_text("face_region.display_name", name, 256)?;
        }
        if let RegionKind::Custom(ref s) = self.kind {
            check_clean_text("face_region.kind", s, 128)?;
        }
        if let Some(lm) = self.detector_landmarks
            && lm.iter().any(|v| !v.is_finite())
        {
            return Err(CatalogError::invalid_field(
                "face_region.detector_landmarks",
                "landmarks must be finite",
            ));
        }
        Ok(())
    }
}

/// Canonical person entity resolved from `CatalogState::people`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonRecord {
    /// Stable person identifier.
    pub id: PersonId,
    /// Display name (e.g. `"Alice Chen"`).
    pub display_name: String,
    /// Optional representative face region `(asset_id, region_id)` for avatar thumbnail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_region: Option<(AssetId, RegionId)>,
    /// Whether this person is hidden from default People grids.
    #[serde(default)]
    pub hidden: bool,
    /// Redirect target when merged into another [`PersonId`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<PersonId>,
}

impl PersonRecord {
    /// Validates person display name.
    pub fn validate(&self) -> Result<()> {
        check_clean_text("person.display_name", &self.display_name, 256)?;
        Ok(())
    }
}

/// Self-contained region split payload for `CatalogOp::SplitFacesToPerson`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionSplit {
    /// Asset containing the face region.
    pub asset_id: AssetId,
    /// Region being split out.
    pub region_id: RegionId,
    /// Prior person ID recorded at split time so replay suppresses `WrongPerson` deterministically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_person_id: Option<PersonId>,
}

/// Publication status recorded in [`PublishRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishStatus {
    /// Successfully exported/uploaded and matching `publish_fingerprint`.
    Published,
    /// Explicitly retracted from the target.
    Retracted,
    /// Last publish attempt failed.
    Failed,
}

/// Source fidelity tier used during publication (`FullOriginal` vs `SmartProxy2048`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishSourceTier {
    /// Rendered from an available Smart Preview / proxy when original was offline.
    SmartProxy2048,
    /// Rendered from full original bytes.
    FullOriginal,
}

/// Raw, non-secret publish provenance record stored per `(target_id, scope_id, asset_id, variant_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishRecord {
    /// Target identifier (non-secret slug/URI).
    pub target_id: String,
    /// Optional scope isolation key (collection ID, tag filter, or query).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    /// Published asset ID.
    pub asset_id: AssetId,
    /// Published variant ID.
    pub variant_id: VariantId,
    /// Deterministic BLAKE3 fingerprint of `(asset_id, variant_id, edit_recipe, metadata, render_preset, target_config)`.
    pub publish_fingerprint: [u8; 32],
    /// Source tier rendered.
    pub source_tier: PublishSourceTier,
    /// Optional remote item/object identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_item_id: Option<String>,
    /// Optional canonical permalink URL (never ephemeral signed/token URLs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    /// Publish timestamp in UTC unix ms.
    pub published_at_ms: i64,
    /// Current publish status.
    pub status: PublishStatus,
}

/// Strips embedded passwords and signed/secret query parameters from a publish URI or target ID.
pub fn sanitize_publish_uri(raw: &str) -> String {
    let stripped = strip_uri_credentials(raw);
    let redacted = if uri_has_inline_password(&stripped) {
        redact_uri_credentials(&stripped)
    } else {
        stripped
    };
    let Some((base, query_and_frag)) = redacted.split_once('?') else {
        return redacted;
    };
    let (query, frag) = match query_and_frag.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (query_and_frag, None),
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !is_secret_query_param(pair))
        .collect();
    let mut out = base.to_owned();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn is_secret_query_param(pair: &str) -> bool {
    let key = pair.split('=').next().unwrap_or("");
    matches!(
        key.to_ascii_lowercase().as_str(),
        "password"
            | "pass"
            | "token"
            | "access_token"
            | "sig"
            | "signature"
            | "sas"
            | "auth"
            | "x-amz-signature"
            | "x-amz-security-token"
            | "x-amz-credential"
    )
}

fn has_secret_query_param(raw: &str) -> bool {
    let Some((_, qf)) = raw.split_once('?') else {
        return false;
    };
    let q = qf.split('#').next().unwrap_or("");
    q.split('&').any(is_secret_query_param)
}

impl PublishRecord {
    /// Validates non-secret record fields.
    pub fn validate(&self) -> Result<()> {
        check_clean_text("publish_record.target_id", &self.target_id, 256)?;
        if uri_has_inline_password(&self.target_id) || has_secret_query_param(&self.target_id) {
            return Err(CatalogError::invalid_field(
                "publish_record.target_id",
                "must not contain embedded credentials or secret tokens",
            ));
        }
        if let Some(sc) = &self.scope_id {
            check_clean_text("publish_record.scope_id", sc, 256)?;
        }
        if let Some(rid) = &self.remote_item_id {
            check_clean_text("publish_record.remote_item_id", rid, 512)?;
        }
        if let Some(url) = &self.remote_url {
            check_clean_text("publish_record.remote_url", url, 2048)?;
            if uri_has_inline_password(url) || has_secret_query_param(url) {
                return Err(CatalogError::invalid_field(
                    "publish_record.remote_url",
                    "must not contain embedded credentials or secret tokens",
                ));
            }
        }
        Ok(())
    }

    /// Canonical typed-tag key (`published|<target_id>`) mirrored for query/provenance inspection.
    pub fn kv_tag_key(
        target_id: &str,
        scope_id: Option<&str>,
        variant_id: &VariantId,
    ) -> Result<TagKey> {
        let suffix = match scope_id {
            Some(sc) => format!("{target_id}:{sc}:{variant_id}"),
            None => format!("{target_id}:{variant_id}"),
        };
        TagKey::new("published", &suffix)
    }
}

/// Strategy for handling tag name collisions during rename or reparent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagCollisionPolicy {
    /// Fail with [`CatalogError::Conflict`] if target path already exists.
    Reject,
    /// Merge source subtree assets into the colliding target path.
    Merge,
    /// Rename moved leaf segment to `new_leaf` to avoid collision.
    Rename(String),
}

/// Strategy for deleting a tag node that may have descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteTagMode {
    /// Delete only the target tag and promote direct/nested children up one level.
    ReparentChildren,
    /// Delete the target tag and its entire descendant subtree (`target|*`).
    DeleteSubtree,
}

/// Node in a hierarchical tag tree with deduplicated subtree asset rollup counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagTreeNode {
    /// Full hierarchical tag path (`"Place|Japan"`).
    pub path: TagPath,
    /// Leaf segment (`"Japan"`).
    pub label: String,
    /// Number of active assets carrying this exact tag.
    pub direct_count: usize,
    /// Deduplicated count of active assets carrying this tag or any descendant `path|*`.
    pub subtree_count: usize,
    /// Number of `Auto`-provenance typed tag assertions under this subtree.
    pub auto_pending_count: usize,
    /// Direct child nodes sorted lexicographically by path.
    pub children: Vec<TagTreeNode>,
}
