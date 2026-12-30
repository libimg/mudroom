use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use mudroom_core::{AssetId, CaptureFingerprint, EndpointUri, LocationRole, RelPath};
use serde::{Deserialize, Serialize};

use crate::{
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        ActorId, Asset, AssetAlias, AssetKey, AssetMetadata, Collection, CollectionId,
        CollectionKind, CollectionRole, ColorLabel, EditDelta, Flag, GpsCoords, IptcCore,
        LinkSuggestion, LinkSuggestionStatus, LocationBinding, LocationKey, Orientation, PairKey,
        Rating, RejectReason, SmartPredicate, TagKey, TagPath, TagProvenance, TagValue,
        TypedTagEntry, Variant, VariantId, VariantRef,
    },
};

/// Current canonical `.mudroom.cat.json` interchange schema version.
pub const CANONICAL_SCHEMA_VERSION: u32 = 1;

/// Maximum NDJSON event log payload accepted by [`decode_events_ndjson`] (64 MiB).
pub const DEFAULT_MAX_NDJSON_BYTES: usize = 64 * 1024 * 1024;

/// Maximum `.mudroom.cat.json` snapshot file size accepted by [`CanonicalCatalogSnapshot::read_from_file`] (128 MiB).
pub const DEFAULT_MAX_SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;

mod serde_map_entries {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

    #[derive(Serialize, Deserialize)]
    struct MapEntry<K, V> {
        key: K,
        value: V,
    }

    pub fn serialize<K, V, S>(
        map: &BTreeMap<K, V>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error>
    where
        K: Serialize,
        V: Serialize,
        S: Serializer,
    {
        let entries: Vec<MapEntry<&K, &V>> = map
            .iter()
            .map(|(key, value)| MapEntry { key, value })
            .collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, K, V, D>(
        deserializer: D,
    ) -> std::result::Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let entries = Vec::<MapEntry<K, V>>::deserialize(deserializer)?;
        let mut map = BTreeMap::new();
        for entry in entries {
            if map.insert(entry.key, entry.value).is_some() {
                return Err(D::Error::custom("duplicate key in catalog map entries"));
            }
        }
        Ok(map)
    }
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

/// Last-Write-Wins register tagged with an [`HlcTimestamp`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LwwRegister<T> {
    /// Stored value (`None` acts as a tombstone when `T = Option<V>`).
    pub value: T,
    /// Write timestamp.
    pub ts: HlcTimestamp,
}

impl<T> LwwRegister<T> {
    /// Creates a register at `ts`.
    pub const fn new(value: T, ts: HlcTimestamp) -> Self {
        Self { value, ts }
    }
}

impl<T: PartialEq + Serialize> LwwRegister<T> {
    /// Merges `other` into `self` deterministically (associative, commutative, idempotent).
    pub fn merge(&mut self, other: Self) {
        match other.ts.cmp(&self.ts) {
            std::cmp::Ordering::Greater => *self = other,
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Equal if other.value != self.value => {
                // Deterministic tie-breaker if two distinct values ever share an identical HLC.
                let a = serde_json::to_string(&self.value).unwrap_or_default();
                let b = serde_json::to_string(&other.value).unwrap_or_default();
                if b > a {
                    *self = other;
                }
            }
            std::cmp::Ordering::Equal => {}
        }
    }
}

fn merge_opt_reg<T: PartialEq + Serialize + Clone>(
    dst: &mut Option<LwwRegister<T>>,
    incoming: &Option<LwwRegister<T>>,
) {
    if let Some(inc) = incoming {
        match dst {
            Some(cur) => cur.merge(inc.clone()),
            None => *dst = Some(inc.clone()),
        }
    }
}

fn set_reg<T: PartialEq + Serialize>(dst: &mut Option<LwwRegister<T>>, value: T, ts: HlcTimestamp) {
    let inc = LwwRegister::new(value, ts);
    match dst {
        Some(cur) => cur.merge(inc),
        None => *dst = Some(inc),
    }
}

/// Stored physical location state inside an asset's location CRDT map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationState {
    /// Semantic role (`Original`, `BackupCopy`, `SmartPreview`, `PreviewCache`).
    #[serde(default)]
    pub role: LocationRole,
    /// Whether bytes were observed present.
    pub present: bool,
    /// Optional byte length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    /// Optional modification time (Unix nanoseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    /// Optional associated `.xmp` sidecar path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_path: Option<RelPath>,
    /// Optional last observed sidecar `blake3` digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_blake3: Option<AssetId>,
}

impl From<&LocationBinding> for LocationState {
    fn from(b: &LocationBinding) -> Self {
        Self {
            role: b.role,
            present: b.present,
            byte_len: b.byte_len,
            mtime_ns: b.mtime_ns,
            sidecar_path: b.sidecar_path.clone(),
            sidecar_blake3: b.sidecar_blake3,
        }
    }
}

/// Per-field CRDT registers for [`CaptureFingerprint`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureFingerprintCrdt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_filename: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_time_utc: Option<LwwRegister<Option<i64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_serial: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_width: Option<LwwRegister<Option<u32>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_height: Option<LwwRegister<Option<u32>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xmp_document_id: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xmp_original_document_id: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dhash_64: Option<LwwRegister<Option<u64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phash_64: Option<LwwRegister<Option<u64>>>,
}

impl CaptureFingerprintCrdt {
    fn is_empty(&self) -> bool {
        self.original_filename.is_none()
            && self.capture_time_utc.is_none()
            && self.camera_make.is_none()
            && self.camera_model.is_none()
            && self.camera_serial.is_none()
            && self.pixel_width.is_none()
            && self.pixel_height.is_none()
            && self.xmp_document_id.is_none()
            && self.xmp_original_document_id.is_none()
            && self.external_id.is_none()
            && self.dhash_64.is_none()
            && self.phash_64.is_none()
    }

    fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.original_filename, &other.original_filename);
        merge_opt_reg(&mut self.capture_time_utc, &other.capture_time_utc);
        merge_opt_reg(&mut self.camera_make, &other.camera_make);
        merge_opt_reg(&mut self.camera_model, &other.camera_model);
        merge_opt_reg(&mut self.camera_serial, &other.camera_serial);
        merge_opt_reg(&mut self.pixel_width, &other.pixel_width);
        merge_opt_reg(&mut self.pixel_height, &other.pixel_height);
        merge_opt_reg(&mut self.xmp_document_id, &other.xmp_document_id);
        merge_opt_reg(
            &mut self.xmp_original_document_id,
            &other.xmp_original_document_id,
        );
        merge_opt_reg(&mut self.external_id, &other.external_id);
        merge_opt_reg(&mut self.dhash_64, &other.dhash_64);
        merge_opt_reg(&mut self.phash_64, &other.phash_64);
    }

    fn apply_non_none(&mut self, fp: &CaptureFingerprint, ts: &HlcTimestamp) {
        if fp.original_filename.is_some() {
            set_reg(
                &mut self.original_filename,
                fp.original_filename.clone(),
                ts.clone(),
            );
        }
        if fp.capture_time_utc.is_some() {
            set_reg(&mut self.capture_time_utc, fp.capture_time_utc, ts.clone());
        }
        if fp.camera_make.is_some() {
            set_reg(&mut self.camera_make, fp.camera_make.clone(), ts.clone());
        }
        if fp.camera_model.is_some() {
            set_reg(&mut self.camera_model, fp.camera_model.clone(), ts.clone());
        }
        if fp.camera_serial.is_some() {
            set_reg(
                &mut self.camera_serial,
                fp.camera_serial.clone(),
                ts.clone(),
            );
        }
        if fp.pixel_width.is_some() {
            set_reg(&mut self.pixel_width, fp.pixel_width, ts.clone());
        }
        if fp.pixel_height.is_some() {
            set_reg(&mut self.pixel_height, fp.pixel_height, ts.clone());
        }
        if fp.xmp_document_id.is_some() {
            set_reg(
                &mut self.xmp_document_id,
                fp.xmp_document_id.clone(),
                ts.clone(),
            );
        }
        if fp.xmp_original_document_id.is_some() {
            set_reg(
                &mut self.xmp_original_document_id,
                fp.xmp_original_document_id.clone(),
                ts.clone(),
            );
        }
        if fp.external_id.is_some() {
            set_reg(&mut self.external_id, fp.external_id.clone(), ts.clone());
        }
        if fp.dhash_64.is_some() {
            set_reg(&mut self.dhash_64, fp.dhash_64, ts.clone());
        }
        if fp.phash_64.is_some() {
            set_reg(&mut self.phash_64, fp.phash_64, ts.clone());
        }
    }

    fn resolve(&self) -> CaptureFingerprint {
        CaptureFingerprint {
            original_filename: self
                .original_filename
                .as_ref()
                .and_then(|r| r.value.clone()),
            capture_time_utc: self.capture_time_utc.as_ref().and_then(|r| r.value),
            camera_make: self.camera_make.as_ref().and_then(|r| r.value.clone()),
            camera_model: self.camera_model.as_ref().and_then(|r| r.value.clone()),
            camera_serial: self.camera_serial.as_ref().and_then(|r| r.value.clone()),
            pixel_width: self.pixel_width.as_ref().and_then(|r| r.value),
            pixel_height: self.pixel_height.as_ref().and_then(|r| r.value),
            xmp_document_id: self.xmp_document_id.as_ref().and_then(|r| r.value.clone()),
            xmp_original_document_id: self
                .xmp_original_document_id
                .as_ref()
                .and_then(|r| r.value.clone()),
            external_id: self.external_id.as_ref().and_then(|r| r.value.clone()),
            dhash_64: self.dhash_64.as_ref().and_then(|r| r.value),
            phash_64: self.phash_64.as_ref().and_then(|r| r.value),
        }
    }

    fn validate(&self) -> Result<()> {
        self.resolve()
            .validate()
            .map_err(|e| CatalogError::invalid_field("capture_fingerprint", e.to_string()))
    }
}

/// CRDT state for a Tier 3 [`LinkSuggestion`] keeping resolution status independent of proposals.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkSuggestionCrdt {
    /// Proposed link candidate (`None` if `ResolveLinkSuggestion` arrived before `ProposeLinkSuggestion`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<LwwRegister<LinkSuggestion>>,
    /// Explicit user decision (`Confirmed` / `Rejected`), overriding `Pending`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<LwwRegister<LinkSuggestionStatus>>,
}

impl LinkSuggestionCrdt {
    fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.proposal, &other.proposal);
        merge_opt_reg(&mut self.resolution, &other.resolution);
    }

    fn validate(&self) -> Result<()> {
        if let Some(ref p) = self.proposal {
            p.value.validate()?;
        }
        Ok(())
    }

    pub(crate) fn resolve(&self) -> Option<LinkSuggestion> {
        let mut s = self.proposal.as_ref()?.value.clone();
        if let Some(ref res) = self.resolution {
            s.status = res.value;
        }
        Some(s)
    }
}

/// Per-field CRDT registers for [`IptcCore`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IptcCoreCrdt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_code: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headline: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rights_marked: Option<LwwRegister<Option<bool>>>,
}

impl IptcCoreCrdt {
    fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.city, &other.city);
        merge_opt_reg(&mut self.state, &other.state);
        merge_opt_reg(&mut self.country, &other.country);
        merge_opt_reg(&mut self.country_code, &other.country_code);
        merge_opt_reg(&mut self.credit, &other.credit);
        merge_opt_reg(&mut self.source, &other.source);
        merge_opt_reg(&mut self.headline, &other.headline);
        merge_opt_reg(&mut self.instructions, &other.instructions);
        merge_opt_reg(&mut self.rights_marked, &other.rights_marked);
    }

    fn apply(&mut self, iptc: &IptcCore, ts: &HlcTimestamp) {
        set_reg(&mut self.city, iptc.city.clone(), ts.clone());
        set_reg(&mut self.state, iptc.state.clone(), ts.clone());
        set_reg(&mut self.country, iptc.country.clone(), ts.clone());
        set_reg(
            &mut self.country_code,
            iptc.country_code.clone(),
            ts.clone(),
        );
        set_reg(&mut self.credit, iptc.credit.clone(), ts.clone());
        set_reg(&mut self.source, iptc.source.clone(), ts.clone());
        set_reg(&mut self.headline, iptc.headline.clone(), ts.clone());
        set_reg(
            &mut self.instructions,
            iptc.instructions.clone(),
            ts.clone(),
        );
        set_reg(&mut self.rights_marked, iptc.rights_marked, ts.clone());
    }

    fn resolve(&self) -> IptcCore {
        IptcCore {
            city: self.city.as_ref().and_then(|r| r.value.clone()),
            state: self.state.as_ref().and_then(|r| r.value.clone()),
            country: self.country.as_ref().and_then(|r| r.value.clone()),
            country_code: self.country_code.as_ref().and_then(|r| r.value.clone()),
            credit: self.credit.as_ref().and_then(|r| r.value.clone()),
            source: self.source.as_ref().and_then(|r| r.value.clone()),
            headline: self.headline.as_ref().and_then(|r| r.value.clone()),
            instructions: self.instructions.as_ref().and_then(|r| r.value.clone()),
            rights_marked: self.rights_marked.as_ref().and_then(|r| r.value),
        }
    }
}

/// Per-field CRDT registers for an asset [`Variant`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VariantCrdt {
    /// Existence tombstone (`true` = present, `false` = deleted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<LwwRegister<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_master: Option<LwwRegister<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub look_profile_id: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_delta: Option<LwwRegister<EditDelta>>,
    /// Per-namespace foreign adjustment passthrough map with tombstone support.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub foreign_passthrough: BTreeMap<String, LwwRegister<Option<String>>>,
}

impl VariantCrdt {
    /// Merges `other` register-wise into `self`.
    pub fn merge_variant(&mut self, other: &Self) {
        self.merge(other);
    }

    fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.active, &other.active);
        merge_opt_reg(&mut self.name, &other.name);
        merge_opt_reg(&mut self.is_master, &other.is_master);
        merge_opt_reg(&mut self.look_profile_id, &other.look_profile_id);
        merge_opt_reg(&mut self.edit_delta, &other.edit_delta);
        for (ns, reg) in &other.foreign_passthrough {
            match self.foreign_passthrough.get_mut(ns) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.foreign_passthrough.insert(ns.clone(), reg.clone());
                }
            }
        }
    }

    fn is_active(&self) -> bool {
        self.active.as_ref().is_some_and(|r| r.value)
    }

    fn validate(&self) -> Result<()> {
        if let Some(name) = &self.name
            && let Some(n) = &name.value
            && (n.is_empty() || n.len() > 256 || n.chars().any(char::is_control))
        {
            return Err(CatalogError::invalid_field(
                "variant.name",
                "must be 1..=256 bytes without control characters",
            ));
        }
        if let Some(lp) = &self.look_profile_id
            && let Some(id) = &lp.value
            && (id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
        {
            return Err(CatalogError::invalid_field(
                "variant.look_profile_id",
                "must be 1..=256 bytes without control characters",
            ));
        }
        for ns in self.foreign_passthrough.keys() {
            if ns.is_empty() || ns.len() > 128 || ns.chars().any(char::is_control) {
                return Err(CatalogError::invalid_field(
                    "variant.foreign_passthrough.namespace",
                    "must be 1..=128 bytes without control characters",
                ));
            }
        }
        if let Some(ed) = &self.edit_delta {
            ed.value.validate()?;
        }
        Ok(())
    }

    pub(crate) fn resolve(&self, id: VariantId) -> Option<Variant> {
        if !self.is_active() {
            return None;
        }
        let foreign_passthrough = self
            .foreign_passthrough
            .iter()
            .filter_map(|(k, r)| r.value.as_ref().map(|v| (k.clone(), v.clone())))
            .collect();
        Some(Variant {
            id,
            name: self.name.as_ref().and_then(|r| r.value.clone()),
            is_master: self.is_master.as_ref().is_some_and(|r| r.value),
            look_profile_id: self.look_profile_id.as_ref().and_then(|r| r.value.clone()),
            edit_delta: self
                .edit_delta
                .as_ref()
                .map_or_else(EditDelta::default, |r| r.value.clone()),
            foreign_passthrough,
        })
    }
}

/// Auto-proposed typed tag state stored inside [`TypedTagCrdt::auto_reg`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoTagState {
    /// Proposed typed tag value.
    pub value: TagValue,
    /// Model identifier.
    pub model: String,
    /// Model version string.
    pub model_version: String,
    /// Confidence score in `0.0..=1.0`.
    pub confidence: f32,
}

impl AutoTagState {
    fn validate(&self) -> Result<()> {
        self.value.validate()?;
        if self.model.trim().is_empty()
            || self.model.len() > 128
            || self.model.chars().any(char::is_control)
        {
            return Err(CatalogError::invalid_field(
                "auto_tag.model",
                "must be 1..=128 bytes without control characters",
            ));
        }
        if self.model_version.trim().is_empty()
            || self.model_version.len() > 128
            || self.model_version.chars().any(char::is_control)
        {
            return Err(CatalogError::invalid_field(
                "auto_tag.model_version",
                "must be 1..=128 bytes without control characters",
            ));
        }
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err(CatalogError::invalid_field(
                "auto_tag.confidence",
                format!("must be finite in 0.0..=1.0, got {}", self.confidence),
            ));
        }
        Ok(())
    }
}

/// Human-curated typed tag override or dismissal tombstone stored inside [`TypedTagCrdt::human_reg`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HumanTagState {
    /// Explicitly set or edited by a human actor.
    Active {
        /// Human-authored value.
        value: TagValue,
        /// Acting user/device identifier.
        actor_id: ActorId,
    },
    /// Explicit dismissal tombstone permanently suppressing `Auto` until a newer `Human` override.
    Rejected {
        /// Acting user/device identifier.
        actor_id: ActorId,
        /// Optional rejection reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<RejectReason>,
    },
    /// Explicit removal clearing prior human/rejected state and any older `Auto` proposal.
    Removed,
}

impl HumanTagState {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Active { value, .. } => value.validate(),
            Self::Removed => Ok(()),
            Self::Rejected { reason, .. } => {
                if let Some(r) = reason {
                    r.validate()?;
                }
                Ok(())
            }
        }
    }
}

/// Split commutative CRDT register pair (`auto_reg` vs `human_reg`) per `(asset_id, tag_key)`.
///
/// `Human` and `Rejected` states in `human_reg` ALWAYS beat `auto_reg` at resolution time
/// regardless of HLC timestamp ordering, guaranteeing commutative replay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TypedTagCrdt {
    /// Pipeline/ML-proposed state (`Auto`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_reg: Option<LwwRegister<Option<AutoTagState>>>,
    /// Human override, confirmation, rejection tombstone, or removal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub human_reg: Option<LwwRegister<HumanTagState>>,
}

impl TypedTagCrdt {
    fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.auto_reg, &other.auto_reg);
        merge_opt_reg(&mut self.human_reg, &other.human_reg);
    }

    fn validate(&self) -> Result<()> {
        if let Some(ar) = &self.auto_reg
            && let Some(auto) = &ar.value
        {
            auto.validate()?;
        }
        if let Some(hr) = &self.human_reg {
            hr.value.validate()?;
        }
        Ok(())
    }

    pub(crate) fn resolve(&self, key: &TagKey) -> (Option<TypedTagEntry>, Option<TagProvenance>) {
        if let Some(hr) = &self.human_reg {
            match &hr.value {
                HumanTagState::Active { value, actor_id } => {
                    return (
                        Some(TypedTagEntry {
                            key: key.clone(),
                            value: value.clone(),
                            provenance: TagProvenance::Human {
                                actor_id: actor_id.clone(),
                            },
                        }),
                        None,
                    );
                }
                HumanTagState::Rejected { actor_id, reason } => {
                    return (
                        None,
                        Some(TagProvenance::Rejected {
                            actor_id: actor_id.clone(),
                            reason: reason.clone(),
                        }),
                    );
                }
                HumanTagState::Removed => {
                    if let Some(ar) = &self.auto_reg
                        && let Some(auto) = &ar.value
                        && ar.ts > hr.ts
                    {
                        return (
                            Some(TypedTagEntry {
                                key: key.clone(),
                                value: auto.value.clone(),
                                provenance: TagProvenance::Auto {
                                    model: auto.model.clone(),
                                    model_version: auto.model_version.clone(),
                                    confidence: auto.confidence,
                                },
                            }),
                            None,
                        );
                    }
                    return (None, None);
                }
            }
        }
        if let Some(ar) = &self.auto_reg
            && let Some(auto) = &ar.value
        {
            return (
                Some(TypedTagEntry {
                    key: key.clone(),
                    value: auto.value.clone(),
                    provenance: TagProvenance::Auto {
                        model: auto.model.clone(),
                        model_version: auto.model_version.clone(),
                        confidence: auto.confidence,
                    },
                }),
                None,
            );
        }
        (None, None)
    }
}

/// Action payload for [`CatalogOp::EditTypedTagProvenance`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TypedTagProvenanceAction {
    /// Promotes an `Auto` proposal into `human_reg` with a pinned `TagValue`.
    Confirm {
        /// Acting user/device identifier.
        actor_id: ActorId,
        /// Pinned confirmed value (cannot be silently overwritten by future `Auto` emissions).
        value: TagValue,
    },
    /// Sets or updates a `Human` typed tag value.
    SetHuman {
        /// Acting user/device identifier.
        actor_id: ActorId,
        /// Human-authored value.
        value: TagValue,
    },
    /// Marks the tag `Rejected` in `human_reg`, suppressing future `Auto` emissions.
    Reject {
        /// Acting user/device identifier.
        actor_id: ActorId,
        /// Optional rejection reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<RejectReason>,
    },
    /// Removes a human/rejected tag override.
    Remove,
}

impl TypedTagProvenanceAction {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Confirm { value: v, .. } | Self::SetHuman { value: v, .. } => v.validate(),
            Self::Remove => Ok(()),
            Self::Reject {
                reason: Some(r), ..
            } => r.validate(),
            Self::Reject { reason: None, .. } => Ok(()),
        }
    }
}

fn merge_surrogate_reg(slot: &mut Option<LwwRegister<bool>>, inc: &Option<LwwRegister<bool>>) {
    let Some(inc_reg) = inc else {
        return;
    };
    match slot {
        None => *slot = Some(inc_reg.clone()),
        Some(cur) => {
            // Verified canonical (`false`) strictly dominates surrogate (`true`) so an offline
            // import can never downgrade a promoted/canonical asset, while preserving associativity.
            match (cur.value, inc_reg.value) {
                (false, true) => {}
                (true, false) => *cur = inc_reg.clone(),
                _ => cur.merge(inc_reg.clone()),
            }
        }
    }
}

fn set_surrogate_reg(slot: &mut Option<LwwRegister<bool>>, is_surrogate: bool, ts: HlcTimestamp) {
    let inc = Some(LwwRegister::new(is_surrogate, ts));
    merge_surrogate_reg(slot, &inc);
}

/// Per-field CRDT state for a content-addressed [`Asset`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssetCrdt {
    /// Existence tombstone (`true` = present, `false` = deleted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<LwwRegister<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<LwwRegister<Option<u64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_key: Option<LwwRegister<Option<PairKey>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating: Option<LwwRegister<Rating>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flag: Option<LwwRegister<Flag>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_label: Option<LwwRegister<Option<ColorLabel>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<LwwRegister<Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rights: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lens: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orientation: Option<LwwRegister<Option<Orientation>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gps: Option<LwwRegister<Option<GpsCoords>>>,
    #[serde(skip_serializing_if = "IptcCoreCrdt::is_empty")]
    pub iptc: IptcCoreCrdt,
    /// True when this asset ID is an unverified offline surrogate awaiting original bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_surrogate: Option<LwwRegister<bool>>,
    /// Per-field capture & perceptual fingerprint registers.
    #[serde(default, skip_serializing_if = "CaptureFingerprintCrdt::is_empty")]
    pub fingerprint: CaptureFingerprintCrdt,
    /// Tag membership map with per-tag tombstone (`true` = tagged, `false` = removed).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<TagPath, LwwRegister<bool>>,
    /// Typed metadata assertions with split `auto_reg` / `human_reg` provenance registers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub typed_tags: BTreeMap<TagKey, TypedTagCrdt>,
    /// Decoupled physical location bindings with per-binding tombstone (`None` = removed).
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub locations: BTreeMap<LocationKey, LwwRegister<Option<LocationState>>>,
    /// Non-destructive edit variants keyed by [`VariantId`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<VariantId, VariantCrdt>,
}

impl IptcCoreCrdt {
    fn is_empty(&self) -> bool {
        self.city.is_none()
            && self.state.is_none()
            && self.country.is_none()
            && self.country_code.is_none()
            && self.credit.is_none()
            && self.source.is_none()
            && self.headline.is_none()
            && self.instructions.is_none()
            && self.rights_marked.is_none()
    }
}

impl AssetCrdt {
    fn is_active(&self) -> bool {
        self.active.as_ref().is_some_and(|r| r.value)
    }

    fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.active, &other.active);
        merge_opt_reg(&mut self.byte_len, &other.byte_len);
        merge_opt_reg(&mut self.format, &other.format);
        merge_opt_reg(&mut self.pair_key, &other.pair_key);
        merge_opt_reg(&mut self.rating, &other.rating);
        merge_opt_reg(&mut self.flag, &other.flag);
        merge_opt_reg(&mut self.color_label, &other.color_label);
        merge_opt_reg(&mut self.title, &other.title);
        merge_opt_reg(&mut self.description, &other.description);
        merge_opt_reg(&mut self.creator, &other.creator);
        merge_opt_reg(&mut self.rights, &other.rights);
        merge_opt_reg(&mut self.capture_time, &other.capture_time);
        merge_opt_reg(&mut self.camera_make, &other.camera_make);
        merge_opt_reg(&mut self.camera_model, &other.camera_model);
        merge_opt_reg(&mut self.lens, &other.lens);
        merge_opt_reg(&mut self.orientation, &other.orientation);
        merge_opt_reg(&mut self.gps, &other.gps);
        self.iptc.merge(&other.iptc);
        merge_surrogate_reg(&mut self.is_surrogate, &other.is_surrogate);
        self.fingerprint.merge(&other.fingerprint);
        for (tag, reg) in &other.tags {
            match self.tags.get_mut(tag) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.tags.insert(tag.clone(), reg.clone());
                }
            }
        }
        for (k, tc) in &other.typed_tags {
            match self.typed_tags.get_mut(k) {
                Some(cur) => cur.merge(tc),
                None => {
                    self.typed_tags.insert(k.clone(), tc.clone());
                }
            }
        }
        for (k, reg) in &other.locations {
            match self.locations.get_mut(k) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.locations.insert(k.clone(), reg.clone());
                }
            }
        }
        for (vid, vc) in &other.variants {
            match self.variants.get_mut(vid) {
                Some(cur) => cur.merge(vc),
                None => {
                    self.variants.insert(vid.clone(), vc.clone());
                }
            }
        }
    }

    fn validate(&self) -> Result<()> {
        if let Some(pk) = &self.pair_key
            && let Some(p) = &pk.value
        {
            p.validate()?;
        }
        if let Some(gps) = &self.gps
            && let Some(g) = &gps.value
        {
            g.validate()?;
        }
        self.fingerprint.validate()?;
        for v in self.variants.values() {
            v.validate()?;
        }
        for tc in self.typed_tags.values() {
            tc.validate()?;
        }
        Ok(())
    }

    pub(crate) fn resolve(&self, id: AssetId) -> Option<Asset> {
        if !self.is_active() {
            return None;
        }
        let tags: BTreeSet<TagPath> = self
            .tags
            .iter()
            .filter(|(_, r)| r.value)
            .map(|(t, _)| t.clone())
            .collect();
        let mut typed_tags = BTreeMap::new();
        let mut rejected_tags = BTreeMap::new();
        for (key, crdt) in &self.typed_tags {
            let (active, rejected) = crdt.resolve(key);
            if let Some(entry) = active {
                typed_tags.insert(key.clone(), entry);
            }
            if let Some(prov) = rejected {
                rejected_tags.insert(key.clone(), prov);
            }
        }
        let locations: Vec<LocationBinding> = self
            .locations
            .iter()
            .filter_map(|(k, r)| {
                r.value.as_ref().map(|st| LocationBinding {
                    endpoint_uri: k.endpoint_uri.clone(),
                    rel_path: k.rel_path.clone(),
                    role: st.role,
                    present: st.present,
                    byte_len: st.byte_len,
                    mtime_ns: st.mtime_ns,
                    sidecar_path: st.sidecar_path.clone(),
                    sidecar_blake3: st.sidecar_blake3,
                })
            })
            .collect();
        let variants: BTreeMap<VariantId, Variant> = self
            .variants
            .iter()
            .filter_map(|(vid, vc)| vc.resolve(vid.clone()).map(|v| (vid.clone(), v)))
            .collect();
        Some(Asset {
            id,
            byte_len: self.byte_len.as_ref().and_then(|r| r.value),
            format: self.format.as_ref().and_then(|r| r.value.clone()),
            pair_key: self.pair_key.as_ref().and_then(|r| r.value.clone()),
            is_surrogate: self.is_surrogate.as_ref().is_some_and(|r| r.value),
            fingerprint: self.fingerprint.resolve(),
            metadata: AssetMetadata {
                rating: self.rating.as_ref().map_or(Rating::UNRATED, |r| r.value),
                flag: self.flag.as_ref().map_or(Flag::None, |r| r.value),
                color_label: self.color_label.as_ref().and_then(|r| r.value.clone()),
                title: self.title.as_ref().and_then(|r| r.value.clone()),
                description: self.description.as_ref().and_then(|r| r.value.clone()),
                creator: self
                    .creator
                    .as_ref()
                    .map_or_else(Vec::new, |r| r.value.clone()),
                rights: self.rights.as_ref().and_then(|r| r.value.clone()),
                capture_time: self.capture_time.as_ref().and_then(|r| r.value.clone()),
                camera_make: self.camera_make.as_ref().and_then(|r| r.value.clone()),
                camera_model: self.camera_model.as_ref().and_then(|r| r.value.clone()),
                lens: self.lens.as_ref().and_then(|r| r.value.clone()),
                orientation: self.orientation.as_ref().and_then(|r| r.value),
                gps: self.gps.as_ref().and_then(|r| r.value),
                iptc: self.iptc.resolve(),
                tags,
                typed_tags,
                rejected_tags,
            },
            locations,
            variants,
        })
    }
}

/// Ordered entry payload for static collections.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CollectionItemState {
    /// Deterministic fractional sort position within the collection.
    pub order_key: f64,
}

impl CollectionItemState {
    fn validate(&self) -> Result<()> {
        if !self.order_key.is_finite() {
            return Err(CatalogError::invalid_field(
                "collection_item.order_key",
                "must be finite",
            ));
        }
        Ok(())
    }
}

/// Per-field CRDT state for a hierarchical [`Collection`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectionCrdt {
    /// Existence tombstone (`true` = present, `false` = deleted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<LwwRegister<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<LwwRegister<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<LwwRegister<Option<CollectionId>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<LwwRegister<CollectionRole>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<LwwRegister<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smart_query: Option<LwwRegister<Option<SmartPredicate>>>,
    /// Ordered static album items with per-item tombstones (`None` = removed).
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub items: BTreeMap<VariantRef, LwwRegister<Option<CollectionItemState>>>,
}

impl CollectionCrdt {
    fn is_active(&self) -> bool {
        self.active.as_ref().is_some_and(|r| r.value)
    }

    fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.active, &other.active);
        merge_opt_reg(&mut self.name, &other.name);
        merge_opt_reg(&mut self.parent_id, &other.parent_id);
        merge_opt_reg(&mut self.role, &other.role);
        merge_opt_reg(&mut self.sort_order, &other.sort_order);
        merge_opt_reg(&mut self.smart_query, &other.smart_query);
        for (vref, reg) in &other.items {
            match self.items.get_mut(vref) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.items.insert(vref.clone(), reg.clone());
                }
            }
        }
    }

    fn validate(&self) -> Result<()> {
        if let Some(name) = &self.name
            && (name.value.trim().is_empty() || name.value.chars().any(char::is_control))
        {
            return Err(CatalogError::invalid_field(
                "collection.name",
                "must be non-empty without control characters",
            ));
        }
        if let Some(sq) = &self.smart_query
            && let Some(q) = &sq.value
        {
            q.validate()?;
        }
        for reg in self.items.values() {
            if let Some(st) = &reg.value {
                st.validate()?;
            }
        }
        Ok(())
    }

    pub(crate) fn resolve(&self, id: CollectionId) -> Option<Collection> {
        if !self.is_active() {
            return None;
        }
        let role = self
            .role
            .as_ref()
            .map_or(CollectionRole::Album, |r| r.value);
        let name = self
            .name
            .as_ref()
            .map_or_else(|| id.to_string(), |r| r.value.clone());
        let kind = if let Some(query) = self.smart_query.as_ref().and_then(|r| r.value.clone()) {
            CollectionKind::Smart { query }
        } else {
            let mut active_items: Vec<(&VariantRef, f64)> = self
                .items
                .iter()
                .filter_map(|(vref, reg)| reg.value.as_ref().map(|st| (vref, st.order_key)))
                .collect();
            active_items.sort_by(|(a_ref, a_ord), (b_ref, b_ord)| {
                a_ord.total_cmp(b_ord).then_with(|| a_ref.cmp(b_ref))
            });
            let items: Vec<VariantRef> = active_items
                .into_iter()
                .map(|(vref, _)| vref.clone())
                .collect();
            if items.is_empty()
                && matches!(
                    role,
                    CollectionRole::Set | CollectionRole::Project | CollectionRole::Group
                )
            {
                CollectionKind::Container
            } else {
                CollectionKind::Static { items }
            }
        };
        Some(Collection {
            id,
            name,
            parent_id: self.parent_id.as_ref().and_then(|r| r.value.clone()),
            role,
            kind,
            sort_order: self.sort_order.as_ref().map_or(0, |r| r.value),
        })
    }
}

/// Typed catalog mutation operation recorded in actor-sharded NDJSON event streams.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CatalogOp {
    /// Registers or updates core immutable-identity attributes of an asset.
    UpsertAsset {
        /// Content-addressed asset ID.
        asset_id: AssetId,
        /// Optional byte size.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byte_len: Option<u64>,
        /// Optional normalized format/extension.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
        /// Optional RAW+JPEG/burst pair key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pair_key: Option<PairKey>,
    },
    /// Tombstones an asset record.
    DeleteAsset {
        /// Target asset ID.
        asset_id: AssetId,
    },
    /// Sets star rating (`-1..=5`).
    SetRating {
        /// Target asset ID.
        asset_id: AssetId,
        /// Rating value.
        rating: Rating,
    },
    /// Sets pick/reject flag.
    SetFlag {
        /// Target asset ID.
        asset_id: AssetId,
        /// Flag value.
        flag: Flag,
    },
    /// Sets or clears color label.
    SetColorLabel {
        /// Target asset ID.
        asset_id: AssetId,
        /// Color label (`None` clears).
        label: Option<ColorLabel>,
    },
    /// Sets or clears `dc:title`.
    SetTitle {
        /// Target asset ID.
        asset_id: AssetId,
        /// Title (`None` clears).
        title: Option<String>,
    },
    /// Sets or clears `dc:description`.
    SetDescription {
        /// Target asset ID.
        asset_id: AssetId,
        /// Caption (`None` clears).
        description: Option<String>,
    },
    /// Replaces `dc:creator`.
    SetCreator {
        /// Target asset ID.
        asset_id: AssetId,
        /// Creator list.
        creator: Vec<String>,
    },
    /// Sets or clears `dc:rights`.
    SetRights {
        /// Target asset ID.
        asset_id: AssetId,
        /// Rights notice (`None` clears).
        rights: Option<String>,
    },
    /// Overwrites all EXIF/camera capture metadata fields (including clearing omitted `None` fields, unlike `UpsertAsset`).
    SetCaptureInfo {
        /// Target asset ID.
        asset_id: AssetId,
        /// Capture timestamp (`exif:DateTimeOriginal`).
        capture_time: Option<String>,
        /// Camera make.
        camera_make: Option<String>,
        /// Camera model.
        camera_model: Option<String>,
        /// Lens model.
        lens: Option<String>,
        /// EXIF orientation (`1..=8`).
        orientation: Option<Orientation>,
        /// GPS coordinates.
        gps: Option<GpsCoords>,
    },
    /// Overwrites all IPTC Core metadata fields (including clearing omitted `None` fields).
    SetIptc {
        /// Target asset ID.
        asset_id: AssetId,
        /// IPTC Core block.
        iptc: IptcCore,
    },
    /// Adds a hierarchical tag (`A|B|C`) to an asset.
    AddTag {
        /// Target asset ID.
        asset_id: AssetId,
        /// Tag path.
        tag: TagPath,
    },
    /// Removes (tombstones) a hierarchical tag from an asset.
    RemoveTag {
        /// Target asset ID.
        asset_id: AssetId,
        /// Tag path.
        tag: TagPath,
    },
    /// Binds or updates a physical replica location for an asset.
    UpsertLocation {
        /// Target asset ID.
        asset_id: AssetId,
        /// Physical binding.
        binding: LocationBinding,
    },
    /// Removes (tombstones) a physical replica location binding.
    RemoveLocation {
        /// Target asset ID.
        asset_id: AssetId,
        /// Location key `(endpoint_uri, rel_path)`.
        key: LocationKey,
    },
    /// Creates or updates a non-destructive edit variant on an asset.
    UpsertVariant {
        /// Target asset ID.
        asset_id: AssetId,
        /// Variant payload.
        variant: Variant,
    },
    /// Tombstones a virtual-copy variant.
    RemoveVariant {
        /// Target asset ID.
        asset_id: AssetId,
        /// Variant ID.
        variant_id: VariantId,
    },
    /// Sets or clears a foreign-namespace adjustment passthrough blob on a variant.
    SetVariantForeignPassthrough {
        /// Target asset ID.
        asset_id: AssetId,
        /// Target variant ID.
        variant_id: VariantId,
        /// Namespace/tool key (e.g. `"crs"`, `"darktable"`, `"cos"`).
        namespace: String,
        /// Verbatim payload (`None` clears).
        payload: Option<String>,
    },
    /// Creates or updates a hierarchical collection node.
    UpsertCollection {
        /// Collection ID.
        id: CollectionId,
        /// Display name.
        name: String,
        /// Optional parent collection/set ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<CollectionId>,
        /// Semantic role.
        role: CollectionRole,
        /// Sort order among sibling collections.
        #[serde(default)]
        sort_order: i64,
        /// Smart predicate when `role == SmartAlbum` (or smart collection).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        smart_query: Option<SmartPredicate>,
    },
    /// Tombstones a collection.
    RemoveCollection {
        /// Collection ID.
        id: CollectionId,
    },
    /// Inserts or reorders a `(asset_id, variant_id)` item in a static collection.
    AddCollectionItem {
        /// Collection ID.
        collection_id: CollectionId,
        /// Item reference.
        item: VariantRef,
        /// Fractional sort position.
        order_key: f64,
    },
    /// Removes (tombstones) an item from a static collection.
    RemoveCollectionItem {
        /// Collection ID.
        collection_id: CollectionId,
        /// Item reference.
        item: VariantRef,
    },
    /// Sets or clears a typed metadata assertion on an asset with explicit provenance.
    SetTypedTag {
        /// Target asset ID.
        asset_id: AssetId,
        /// Normalized tag key (`namespace|name`).
        key: TagKey,
        /// Typed tag value (`None` removes for `Human` or clears `Auto`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<TagValue>,
        /// Provenance (`Human`, `Auto`, or `Rejected`).
        provenance: TagProvenance,
    },
    /// Transitions provenance on a typed tag (`Confirm`, `SetHuman`, `Reject`, `Remove`).
    EditTypedTagProvenance {
        /// Target asset ID.
        asset_id: AssetId,
        /// Normalized tag key (`namespace|name`).
        key: TagKey,
        /// Provenance transition action.
        action: TypedTagProvenanceAction,
    },
    /// Marks whether an asset ID is an unverified offline surrogate (`true`) or canonical (`false`).
    SetAssetSurrogate {
        /// Target asset ID.
        asset_id: AssetId,
        /// Whether the asset ID is a temporary offline surrogate.
        is_surrogate: bool,
    },
    /// Sets non-empty fields of [`CaptureFingerprint`] onto an asset.
    SetCaptureFingerprint {
        /// Target asset ID.
        asset_id: AssetId,
        /// Capture and perceptual fingerprint payload.
        fingerprint: CaptureFingerprint,
    },
    /// Atomically promotes an offline surrogate / preview-only `from_id` to canonical `blake3` `to_id`,
    /// recording an alias tombstone so older replicas converge rather than resurrecting `from_id`.
    PromoteAsset {
        /// Retired surrogate or preview-only asset ID.
        from_id: AssetId,
        /// Canonical `blake3` asset ID.
        to_id: AssetId,
        /// Optional promotion rationale.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Emits a Tier 3 ambiguous/fuzzy link suggestion for user confirmation.
    ProposeLinkSuggestion {
        /// Link suggestion payload.
        suggestion: LinkSuggestion,
    },
    /// Confirms or rejects a pending Tier 3 link suggestion.
    ResolveLinkSuggestion {
        /// Suggestion identifier (`ls-<16hex>`).
        suggestion_id: String,
        /// Resolution status (`Confirmed` or `Rejected`).
        status: LinkSuggestionStatus,
    },
}

impl CatalogOp {
    /// Validates operation invariants (finite floats, bounds, clean strings).
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::UpsertAsset {
                pair_key: Some(pk), ..
            } => pk.validate(),
            Self::SetCaptureInfo { gps: Some(g), .. } => g.validate(),
            Self::SetCaptureFingerprint { fingerprint, .. } => fingerprint
                .validate()
                .map_err(|e| CatalogError::invalid_field("capture_fingerprint", e.to_string())),
            Self::PromoteAsset {
                from_id,
                to_id,
                reason,
            } => AssetAlias {
                from_id: *from_id,
                to_id: *to_id,
                reason: reason.clone(),
            }
            .validate(),
            Self::ProposeLinkSuggestion { suggestion } => suggestion.validate(),
            Self::ResolveLinkSuggestion {
                suggestion_id,
                status,
            } => {
                if suggestion_id.trim().is_empty()
                    || suggestion_id.len() > 128
                    || suggestion_id.chars().any(char::is_control)
                {
                    return Err(CatalogError::invalid_field(
                        "suggestion_id",
                        "must be 1..=128 bytes without control characters",
                    ));
                }
                if *status == LinkSuggestionStatus::Pending {
                    return Err(CatalogError::invalid_field(
                        "suggestion_status",
                        "cannot resolve link suggestion to Pending",
                    ));
                }
                Ok(())
            }
            Self::UpsertVariant { variant, .. } => variant.validate(),
            Self::SetTypedTag {
                value, provenance, ..
            } => {
                if let Some(v) = value {
                    v.validate()?;
                }
                provenance.validate()
            }
            Self::EditTypedTagProvenance { action, .. } => action.validate(),
            Self::SetVariantForeignPassthrough { namespace, .. } => {
                if namespace.is_empty()
                    || namespace.len() > 128
                    || namespace.chars().any(char::is_control)
                {
                    return Err(CatalogError::invalid_field(
                        "namespace",
                        "must be 1..=128 bytes without control characters",
                    ));
                }
                Ok(())
            }
            Self::UpsertCollection {
                name,
                smart_query: Some(q),
                ..
            } => {
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err(CatalogError::invalid_field(
                        "collection.name",
                        "must be non-empty without control characters",
                    ));
                }
                q.validate()
            }
            Self::UpsertCollection { name, .. } => {
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err(CatalogError::invalid_field(
                        "collection.name",
                        "must be non-empty without control characters",
                    ));
                }
                Ok(())
            }
            Self::AddCollectionItem { order_key, .. } => {
                if !order_key.is_finite() {
                    return Err(CatalogError::invalid_field("order_key", "must be finite"));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Timestamped CRDT catalog mutation event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogEvent {
    /// HLC timestamp of the mutation.
    pub ts: HlcTimestamp,
    /// Mutation payload.
    #[serde(flatten)]
    pub op: CatalogOp,
}

impl CatalogEvent {
    /// Constructs and validates a [`CatalogEvent`].
    pub fn new(ts: HlcTimestamp, op: CatalogOp) -> Result<Self> {
        op.validate()?;
        Ok(Self { ts, op })
    }

    /// Validates event payload invariants.
    pub fn validate(&self) -> Result<()> {
        self.op.validate()
    }
}

/// Replicated CRDT catalog state supporting deterministic associative/commutative/idempotent merge.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogState {
    /// Logical catalog identifier.
    pub catalog_id: String,
    /// Assets keyed by validated `blake3` [`AssetKey`].
    #[serde(default)]
    pub assets: BTreeMap<AssetKey, AssetCrdt>,
    /// Surrogate-to-canonical promotion aliases keyed by retired `from_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<AssetKey, LwwRegister<AssetAlias>>,
    /// Tier 3 link suggestions keyed by deterministic `ls-<16hex>` ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub link_suggestions: BTreeMap<String, LinkSuggestionCrdt>,
    /// Hierarchical collections keyed by [`CollectionId`].
    #[serde(default)]
    pub collections: BTreeMap<CollectionId, CollectionCrdt>,
    /// Highest observed [`HlcTimestamp`] per actor.
    #[serde(default)]
    pub actor_watermarks: BTreeMap<ActorId, HlcTimestamp>,
}

impl CatalogState {
    /// Creates an empty [`CatalogState`] for `catalog_id`.
    pub fn new(catalog_id: impl Into<String>) -> Result<Self> {
        let catalog_id = catalog_id.into();
        if catalog_id.trim().is_empty() || catalog_id.chars().any(char::is_control) {
            return Err(CatalogError::invalid_field(
                "catalog_id",
                "must be non-empty without control characters",
            ));
        }
        Ok(Self {
            catalog_id,
            assets: BTreeMap::new(),
            aliases: BTreeMap::new(),
            link_suggestions: BTreeMap::new(),
            collections: BTreeMap::new(),
            actor_watermarks: BTreeMap::new(),
        })
    }

    /// Validates all nested CRDT registers.
    pub fn validate(&self) -> Result<()> {
        if self.catalog_id.trim().is_empty() || self.catalog_id.chars().any(char::is_control) {
            return Err(CatalogError::invalid_field(
                "catalog_id",
                "must be non-empty without control characters",
            ));
        }
        for a in self.assets.values() {
            a.validate()?;
        }
        for (k, reg) in &self.aliases {
            if k.as_asset_id() != reg.value.from_id {
                return Err(CatalogError::invalid_field(
                    "aliases",
                    format!(
                        "alias key '{}' does not match from_id '{}'",
                        k, reg.value.from_id
                    ),
                ));
            }
            reg.value.validate()?;
        }
        for (sid, ls) in &self.link_suggestions {
            if let Some(ref prop) = ls.proposal
                && sid != &prop.value.id
            {
                return Err(CatalogError::invalid_field(
                    "link_suggestions",
                    format!(
                        "suggestion key '{sid}' does not match proposal id '{}'",
                        prop.value.id
                    ),
                ));
            }
            ls.validate()?;
        }
        for c in self.collections.values() {
            c.validate()?;
        }
        for (actor, ts) in &self.actor_watermarks {
            if actor != &ts.actor_id {
                return Err(CatalogError::invalid_field(
                    "actor_watermarks",
                    format!(
                        "watermark key '{actor}' does not match timestamp actor '{}'",
                        ts.actor_id
                    ),
                ));
            }
        }
        Ok(())
    }

    fn record_watermark(&mut self, ts: &HlcTimestamp) {
        match self.actor_watermarks.get_mut(&ts.actor_id) {
            Some(cur) if ts > cur => *cur = ts.clone(),
            Some(_) => {}
            None => {
                self.actor_watermarks
                    .insert(ts.actor_id.clone(), ts.clone());
            }
        }
    }

    /// Applies a single validated [`CatalogEvent`] idempotently.
    ///
    /// Positive asset/variant/collection ops use update-wins LWW against `DeleteAsset` /
    /// `RemoveVariant` / `RemoveCollection`: any positive edit with a strictly newer HLC
    /// resurrects the entity, while older edits remain superseded by the tombstone.
    pub fn apply_event(&mut self, event: &CatalogEvent) -> Result<()> {
        event.validate()?;
        self.record_watermark(&event.ts);
        let ts = event.ts.clone();
        match &event.op {
            CatalogOp::UpsertAsset {
                asset_id,
                byte_len,
                format,
                pair_key,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                if byte_len.is_some() {
                    set_reg(&mut a.byte_len, *byte_len, ts.clone());
                }
                if format.is_some() {
                    set_reg(&mut a.format, format.clone(), ts.clone());
                }
                if pair_key.is_some() {
                    set_reg(&mut a.pair_key, pair_key.clone(), ts);
                }
            }
            CatalogOp::DeleteAsset { asset_id } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, false, ts);
            }
            CatalogOp::SetRating { asset_id, rating } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.rating, *rating, ts);
            }
            CatalogOp::SetFlag { asset_id, flag } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.flag, *flag, ts);
            }
            CatalogOp::SetColorLabel { asset_id, label } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.color_label, label.clone(), ts);
            }
            CatalogOp::SetTitle { asset_id, title } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.title, title.clone(), ts);
            }
            CatalogOp::SetDescription {
                asset_id,
                description,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.description, description.clone(), ts);
            }
            CatalogOp::SetCreator { asset_id, creator } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.creator, creator.clone(), ts);
            }
            CatalogOp::SetRights { asset_id, rights } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.rights, rights.clone(), ts);
            }
            CatalogOp::SetCaptureInfo {
                asset_id,
                capture_time,
                camera_make,
                camera_model,
                lens,
                orientation,
                gps,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_reg(&mut a.capture_time, capture_time.clone(), ts.clone());
                set_reg(&mut a.camera_make, camera_make.clone(), ts.clone());
                set_reg(&mut a.camera_model, camera_model.clone(), ts.clone());
                set_reg(&mut a.lens, lens.clone(), ts.clone());
                set_reg(&mut a.orientation, *orientation, ts.clone());
                set_reg(&mut a.gps, *gps, ts);
            }
            CatalogOp::SetIptc { asset_id, iptc } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                a.iptc.apply(iptc, &ts);
            }
            CatalogOp::AddTag { asset_id, tag } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                let inc = LwwRegister::new(true, ts);
                match a.tags.get_mut(tag) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        a.tags.insert(tag.clone(), inc);
                    }
                }
            }
            CatalogOp::RemoveTag { asset_id, tag } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let inc = LwwRegister::new(false, ts);
                match a.tags.get_mut(tag) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        a.tags.insert(tag.clone(), inc);
                    }
                }
            }
            CatalogOp::SetTypedTag {
                asset_id,
                key,
                value,
                provenance,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                match provenance {
                    TagProvenance::Auto {
                        model,
                        model_version,
                        confidence,
                    } => {
                        if value.is_some() {
                            set_reg(&mut a.active, true, ts.clone());
                        }
                        let tc = a.typed_tags.entry(key.clone()).or_default();
                        let state = value.as_ref().map(|v| AutoTagState {
                            value: v.clone(),
                            model: model.clone(),
                            model_version: model_version.clone(),
                            confidence: *confidence,
                        });
                        set_reg(&mut tc.auto_reg, state, ts);
                    }
                    TagProvenance::Human { actor_id } => {
                        if value.is_some() {
                            set_reg(&mut a.active, true, ts.clone());
                        }
                        let tc = a.typed_tags.entry(key.clone()).or_default();
                        let state = match value {
                            Some(v) => HumanTagState::Active {
                                value: v.clone(),
                                actor_id: actor_id.clone(),
                            },
                            None => HumanTagState::Removed,
                        };
                        set_reg(&mut tc.human_reg, state, ts);
                    }
                    TagProvenance::Rejected { actor_id, reason } => {
                        let tc = a.typed_tags.entry(key.clone()).or_default();
                        set_reg(
                            &mut tc.human_reg,
                            HumanTagState::Rejected {
                                actor_id: actor_id.clone(),
                                reason: reason.clone(),
                            },
                            ts,
                        );
                    }
                }
            }
            CatalogOp::EditTypedTagProvenance {
                asset_id,
                key,
                action,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                match action {
                    TypedTagProvenanceAction::Confirm { actor_id, value } => {
                        set_reg(&mut a.active, true, ts.clone());
                        let tc = a.typed_tags.entry(key.clone()).or_default();
                        set_reg(
                            &mut tc.human_reg,
                            HumanTagState::Active {
                                value: value.clone(),
                                actor_id: actor_id.clone(),
                            },
                            ts,
                        );
                    }
                    TypedTagProvenanceAction::SetHuman { actor_id, value } => {
                        set_reg(&mut a.active, true, ts.clone());
                        let tc = a.typed_tags.entry(key.clone()).or_default();
                        set_reg(
                            &mut tc.human_reg,
                            HumanTagState::Active {
                                value: value.clone(),
                                actor_id: actor_id.clone(),
                            },
                            ts,
                        );
                    }
                    TypedTagProvenanceAction::Reject { actor_id, reason } => {
                        let tc = a.typed_tags.entry(key.clone()).or_default();
                        set_reg(
                            &mut tc.human_reg,
                            HumanTagState::Rejected {
                                actor_id: actor_id.clone(),
                                reason: reason.clone(),
                            },
                            ts,
                        );
                    }
                    TypedTagProvenanceAction::Remove => {
                        let tc = a.typed_tags.entry(key.clone()).or_default();
                        set_reg(&mut tc.human_reg, HumanTagState::Removed, ts);
                    }
                }
            }
            CatalogOp::UpsertLocation { asset_id, binding } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                let key = binding.key();
                let inc = LwwRegister::new(Some(LocationState::from(binding)), ts);
                match a.locations.get_mut(&key) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        a.locations.insert(key, inc);
                    }
                }
            }
            CatalogOp::RemoveLocation { asset_id, key } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let inc = LwwRegister::new(None, ts);
                match a.locations.get_mut(key) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        a.locations.insert(key.clone(), inc);
                    }
                }
            }
            CatalogOp::UpsertVariant { asset_id, variant } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                let vc = a.variants.entry(variant.id.clone()).or_default();
                set_reg(&mut vc.active, true, ts.clone());
                set_reg(&mut vc.name, variant.name.clone(), ts.clone());
                set_reg(&mut vc.is_master, variant.is_master, ts.clone());
                set_reg(
                    &mut vc.look_profile_id,
                    variant.look_profile_id.clone(),
                    ts.clone(),
                );
                set_reg(&mut vc.edit_delta, variant.edit_delta.clone(), ts.clone());
                for (ns, payload) in &variant.foreign_passthrough {
                    let inc = LwwRegister::new(Some(payload.clone()), ts.clone());
                    match vc.foreign_passthrough.get_mut(ns) {
                        Some(cur) => cur.merge(inc),
                        None => {
                            vc.foreign_passthrough.insert(ns.clone(), inc);
                        }
                    }
                }
            }
            CatalogOp::RemoveVariant {
                asset_id,
                variant_id,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let vc = a.variants.entry(variant_id.clone()).or_default();
                set_reg(&mut vc.active, false, ts);
            }
            CatalogOp::SetVariantForeignPassthrough {
                asset_id,
                variant_id,
                namespace,
                payload,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let vc = a.variants.entry(variant_id.clone()).or_default();
                if payload.is_some() {
                    set_reg(&mut a.active, true, ts.clone());
                    set_reg(&mut vc.active, true, ts.clone());
                }
                let inc = LwwRegister::new(payload.clone(), ts);
                match vc.foreign_passthrough.get_mut(namespace) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        vc.foreign_passthrough.insert(namespace.clone(), inc);
                    }
                }
            }
            CatalogOp::UpsertCollection {
                id,
                name,
                parent_id,
                role,
                sort_order,
                smart_query,
            } => {
                let c = self.collections.entry(id.clone()).or_default();
                set_reg(&mut c.active, true, ts.clone());
                set_reg(&mut c.name, name.clone(), ts.clone());
                set_reg(&mut c.parent_id, parent_id.clone(), ts.clone());
                set_reg(&mut c.role, *role, ts.clone());
                set_reg(&mut c.sort_order, *sort_order, ts.clone());
                set_reg(&mut c.smart_query, smart_query.clone(), ts);
            }
            CatalogOp::RemoveCollection { id } => {
                let c = self.collections.entry(id.clone()).or_default();
                set_reg(&mut c.active, false, ts);
            }
            CatalogOp::AddCollectionItem {
                collection_id,
                item,
                order_key,
            } => {
                let norm_item = VariantRef {
                    asset_id: self.resolve_alias_id(item.asset_id),
                    variant_id: item.variant_id.clone(),
                };
                let c = self.collections.entry(collection_id.clone()).or_default();
                set_reg(&mut c.active, true, ts.clone());
                let norm_order = if *order_key == 0.0 { 0.0 } else { *order_key };
                let inc = LwwRegister::new(
                    Some(CollectionItemState {
                        order_key: norm_order,
                    }),
                    ts,
                );
                match c.items.get_mut(&norm_item) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        c.items.insert(norm_item, inc);
                    }
                }
            }
            CatalogOp::RemoveCollectionItem {
                collection_id,
                item,
            } => {
                let norm_item = VariantRef {
                    asset_id: self.resolve_alias_id(item.asset_id),
                    variant_id: item.variant_id.clone(),
                };
                let c = self.collections.entry(collection_id.clone()).or_default();
                let inc = LwwRegister::new(None, ts);
                match c.items.get_mut(&norm_item) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        c.items.insert(norm_item, inc);
                    }
                }
            }
            CatalogOp::SetAssetSurrogate {
                asset_id,
                is_surrogate,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_surrogate_reg(&mut a.is_surrogate, *is_surrogate, ts);
            }
            CatalogOp::SetCaptureFingerprint {
                asset_id,
                fingerprint,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                a.fingerprint.apply_non_none(fingerprint, &ts);
            }
            CatalogOp::PromoteAsset {
                from_id,
                to_id,
                reason,
            } => {
                if *to_id != *from_id {
                    let alias = AssetAlias {
                        from_id: *from_id,
                        to_id: *to_id,
                        reason: reason.clone(),
                    };
                    let inc = LwwRegister::new(alias, ts.clone());
                    let won = match self.aliases.get_mut(&AssetKey(*from_id)) {
                        Some(cur) => {
                            cur.merge(inc);
                            cur.value.to_id == *to_id
                        }
                        None => {
                            self.aliases.insert(AssetKey(*from_id), inc);
                            true
                        }
                    };
                    if won {
                        let canonical_to = self.resolve_alias_id(*to_id);
                        if canonical_to != *from_id {
                            self.migrate_alias_in_place(*from_id, canonical_to, &ts);
                        }
                    }
                }
            }
            CatalogOp::ProposeLinkSuggestion { suggestion } => {
                let mut normalized = suggestion.clone();
                normalized.target_asset_id = self.resolve_alias_id(normalized.target_asset_id);
                let sid = normalized.id.clone();
                let entry = self.link_suggestions.entry(sid).or_default();
                set_reg(&mut entry.proposal, normalized, ts);
            }
            CatalogOp::ResolveLinkSuggestion {
                suggestion_id,
                status,
            } => {
                let entry = self
                    .link_suggestions
                    .entry(suggestion_id.clone())
                    .or_default();
                set_reg(&mut entry.resolution, *status, ts);
            }
        }
        Ok(())
    }

    /// Resolves any recorded promotion alias chain (`from_id -> ... -> canonical_id`).
    ///
    /// If concurrent merges introduce a cycle, deterministically breaks the cycle using the
    /// newest HLC timestamp edge in the cycle (tie-breaking on `from_id`) so every member
    /// resolves to the same canonical [`AssetId`] regardless of arrival order.
    pub fn resolve_alias_id(&self, id: AssetId) -> AssetId {
        let mut cur = id;
        let mut visited: Vec<(AssetId, &LwwRegister<AssetAlias>)> = Vec::new();
        let max_steps = self.aliases.len().saturating_add(1).max(16);
        for _ in 0..max_steps {
            let Some(reg) = self.aliases.get(&AssetKey(cur)) else {
                break;
            };
            if let Some(pos) = visited.iter().position(|(seen, _)| *seen == cur) {
                let cycle = &visited[pos..];
                if let Some((_, winner)) = cycle.iter().max_by(|(ka, ra), (kb, rb)| {
                    ra.ts
                        .cmp(&rb.ts)
                        .then_with(|| AssetKey(*ka).cmp(&AssetKey(*kb)))
                }) {
                    return winner.value.to_id;
                }
                break;
            }
            visited.push((cur, reg));
            cur = reg.value.to_id;
        }
        cur
    }

    fn migrate_alias_in_place(&mut self, from_id: AssetId, to_id: AssetId, ts: &HlcTimestamp) {
        if from_id == to_id {
            return;
        }
        if let Some(old_asset) = self.assets.remove(&AssetKey(from_id)) {
            match self.assets.get_mut(&AssetKey(to_id)) {
                Some(target) => target.merge(&old_asset),
                None => {
                    self.assets.insert(AssetKey(to_id), old_asset);
                }
            }
        }
        let target = self.assets.entry(AssetKey(to_id)).or_default();
        set_surrogate_reg(&mut target.is_surrogate, false, ts.clone());

        // Rewrite any static collection memberships referencing `from_id` -> `to_id` commutatively.
        for col in self.collections.values_mut() {
            let keys_to_move: Vec<VariantRef> = col
                .items
                .keys()
                .filter(|vref| vref.asset_id == from_id)
                .cloned()
                .collect();
            for old_vref in keys_to_move {
                if let Some(reg) = col.items.remove(&old_vref) {
                    let new_vref = VariantRef {
                        asset_id: to_id,
                        variant_id: old_vref.variant_id,
                    };
                    match col.items.get_mut(&new_vref) {
                        Some(cur) => cur.merge(reg),
                        None => {
                            col.items.insert(new_vref, reg);
                        }
                    }
                }
            }
        }

        // Rewrite pending link suggestions pointing at `from_id` to `to_id`.
        for ls in self.link_suggestions.values_mut() {
            if let Some(ref mut prop) = ls.proposal
                && prop.value.target_asset_id == from_id
            {
                prop.value.target_asset_id = to_id;
            }
        }
    }

    fn normalize_aliases_after_merge(&mut self) {
        let pairs: Vec<(AssetId, AssetId, HlcTimestamp)> = self
            .aliases
            .values()
            .map(|r| {
                (
                    r.value.from_id,
                    self.resolve_alias_id(r.value.to_id),
                    r.ts.clone(),
                )
            })
            .collect();
        for (from_id, to_id, ts) in pairs {
            self.migrate_alias_in_place(from_id, to_id, &ts);
        }
    }

    /// Applies a slice of events atomically and deterministically (order-independent, idempotent).
    ///
    /// Pre-validates every event before mutating `self`, leaving state unchanged if any event fails.
    pub fn apply_events(&mut self, events: &[CatalogEvent]) -> Result<()> {
        for ev in events {
            ev.validate()?;
        }
        for ev in events {
            self.apply_event(ev)?;
        }
        Ok(())
    }

    /// Merges `other` into `self` (associative, commutative, idempotent, tombstone-safe).
    ///
    /// If two states have distinct non-empty `catalog_id`s, the lexicographically smaller ID
    /// wins deterministically to preserve commutativity and associativity.
    pub fn merge(&mut self, other: &Self) {
        if self.catalog_id.is_empty() && !other.catalog_id.is_empty() {
            self.catalog_id = other.catalog_id.clone();
        } else if !other.catalog_id.is_empty() && other.catalog_id < self.catalog_id {
            // Deterministic tie-breaker if two differently-named states are ever merged.
            self.catalog_id = other.catalog_id.clone();
        }

        for (id, other_asset) in &other.assets {
            match self.assets.get_mut(id) {
                Some(cur) => cur.merge(other_asset),
                None => {
                    self.assets.insert(*id, other_asset.clone());
                }
            }
        }
        for (from_key, other_alias) in &other.aliases {
            match self.aliases.get_mut(from_key) {
                Some(cur) => cur.merge(other_alias.clone()),
                None => {
                    self.aliases.insert(*from_key, other_alias.clone());
                }
            }
        }
        for (sid, other_ls) in &other.link_suggestions {
            match self.link_suggestions.get_mut(sid) {
                Some(cur) => cur.merge(other_ls),
                None => {
                    self.link_suggestions.insert(sid.clone(), other_ls.clone());
                }
            }
        }
        for (cid, other_col) in &other.collections {
            match self.collections.get_mut(cid) {
                Some(cur) => cur.merge(other_col),
                None => {
                    self.collections.insert(cid.clone(), other_col.clone());
                }
            }
        }
        for (actor, ts) in &other.actor_watermarks {
            self.record_watermark(ts);
            let _ = actor;
        }
        self.normalize_aliases_after_merge();
    }

    /// Pure functional merge returning a new combined [`CatalogState`].
    pub fn merged(&self, other: &Self) -> Self {
        let mut out = self.clone();
        out.merge(other);
        out
    }

    /// Resolves a single active [`Asset`] by [`AssetId`], following any promotion aliases.
    pub fn get_asset(&self, id: AssetId) -> Option<Asset> {
        let canon = self.resolve_alias_id(id);
        self.assets.get(&AssetKey(canon))?.resolve(canon)
    }

    /// Resolves all Tier 3 [`LinkSuggestion`]s ordered deterministically by ID.
    pub fn link_suggestions(&self) -> Vec<LinkSuggestion> {
        self.link_suggestions
            .values()
            .filter_map(LinkSuggestionCrdt::resolve)
            .collect()
    }

    /// Resolves a single [`LinkSuggestion`] by ID.
    pub fn get_link_suggestion(&self, id: &str) -> Option<LinkSuggestion> {
        self.link_suggestions
            .get(id)
            .and_then(LinkSuggestionCrdt::resolve)
    }

    /// Resolves all active (non-tombstoned) assets in deterministic `blake3` key order.
    pub fn active_assets(&self) -> Vec<Asset> {
        self.assets
            .iter()
            .filter_map(|(k, a)| a.resolve(k.as_asset_id()))
            .collect()
    }

    /// Resolves a single active [`Collection`] by [`CollectionId`].
    pub fn get_collection(&self, id: &CollectionId) -> Option<Collection> {
        self.collections.get(id)?.resolve(id.clone())
    }

    /// Resolves all active (non-tombstoned) collections sorted by `(sort_order, id)`.
    pub fn active_collections(&self) -> Vec<Collection> {
        let mut cols: Vec<Collection> = self
            .collections
            .iter()
            .filter_map(|(id, c)| c.resolve(id.clone()))
            .collect();
        cols.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| a.id.cmp(&b.id))
        });
        cols
    }

    /// Finds an active asset bound to `(endpoint_uri, rel_path)`.
    pub fn find_by_location(
        &self,
        endpoint_uri: &EndpointUri,
        rel_path: &RelPath,
    ) -> Option<Asset> {
        let key = LocationKey {
            endpoint_uri: endpoint_uri.clone(),
            rel_path: rel_path.clone(),
        };
        self.assets.iter().find_map(|(aid, ac)| {
            if ac.locations.get(&key).is_some_and(|r| r.value.is_some()) {
                ac.resolve(aid.as_asset_id())
            } else {
                None
            }
        })
    }

    /// Finds all active assets sharing `pair_key` (e.g., `RAW + JPEG` companions).
    pub fn find_by_pair(&self, pair_key: &PairKey) -> Vec<Asset> {
        self.active_assets()
            .into_iter()
            .filter(|a| a.pair_key.as_ref() == Some(pair_key))
            .collect()
    }

    /// Evaluates a smart collection's predicate against all active assets.
    pub fn evaluate_smart_collection(&self, id: &CollectionId) -> Result<Vec<Asset>> {
        let col = self
            .get_collection(id)
            .ok_or_else(|| CatalogError::NotFound(format!("collection '{id}'")))?;
        match col.kind {
            CollectionKind::Smart { query } => Ok(self
                .active_assets()
                .into_iter()
                .filter(|a| query.matches_in(a, self))
                .collect()),
            _ => Err(CatalogError::invalid_field(
                "collection",
                format!("'{id}' is not a smart collection"),
            )),
        }
    }

    /// Materializes a deterministic sequence of canonical [`CatalogEvent`]s representing all
    /// active assets and collections in `self` using the current wall clock (`now_unix_ms`).
    pub fn to_seed_events_now(&self, actor_id: &ActorId) -> Result<Vec<CatalogEvent>> {
        self.to_seed_events(actor_id, crate::common::now_unix_ms())
    }

    /// Materializes a deterministic sequence of canonical [`CatalogEvent`]s representing all
    /// active assets and collections in `self` (used when seeding a checkout from a snapshot or foreign catalog).
    pub fn to_seed_events(&self, actor_id: &ActorId, now_ms: i64) -> Result<Vec<CatalogEvent>> {
        let mut clock = HlcClock::new(actor_id.clone(), now_ms);
        if let Some(wm) = self.actor_watermarks.get(actor_id) {
            clock.receive(now_ms, wm);
        }
        let mut events = Vec::new();
        for asset in self.active_assets() {
            events.push(CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertAsset {
                    asset_id: asset.id,
                    byte_len: asset.byte_len,
                    format: asset.format.clone(),
                    pair_key: asset.pair_key.clone(),
                },
            )?);
            if asset.is_surrogate {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetAssetSurrogate {
                        asset_id: asset.id,
                        is_surrogate: true,
                    },
                )?);
            }
            if !asset.fingerprint.is_empty() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetCaptureFingerprint {
                        asset_id: asset.id,
                        fingerprint: asset.fingerprint.clone(),
                    },
                )?);
            }
            let m = &asset.metadata;
            if m.rating != Rating::UNRATED {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetRating {
                        asset_id: asset.id,
                        rating: m.rating,
                    },
                )?);
            }
            if m.flag != Flag::None {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetFlag {
                        asset_id: asset.id,
                        flag: m.flag,
                    },
                )?);
            }
            if m.color_label.is_some() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetColorLabel {
                        asset_id: asset.id,
                        label: m.color_label.clone(),
                    },
                )?);
            }
            if m.title.is_some() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetTitle {
                        asset_id: asset.id,
                        title: m.title.clone(),
                    },
                )?);
            }
            if m.description.is_some() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetDescription {
                        asset_id: asset.id,
                        description: m.description.clone(),
                    },
                )?);
            }
            if !m.creator.is_empty() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetCreator {
                        asset_id: asset.id,
                        creator: m.creator.clone(),
                    },
                )?);
            }
            if m.rights.is_some() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetRights {
                        asset_id: asset.id,
                        rights: m.rights.clone(),
                    },
                )?);
            }
            if m.capture_time.is_some()
                || m.camera_make.is_some()
                || m.camera_model.is_some()
                || m.lens.is_some()
                || m.orientation.is_some()
                || m.gps.is_some()
            {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetCaptureInfo {
                        asset_id: asset.id,
                        capture_time: m.capture_time.clone(),
                        camera_make: m.camera_make.clone(),
                        camera_model: m.camera_model.clone(),
                        lens: m.lens.clone(),
                        orientation: m.orientation,
                        gps: m.gps,
                    },
                )?);
            }
            if m.iptc != IptcCore::default() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetIptc {
                        asset_id: asset.id,
                        iptc: m.iptc.clone(),
                    },
                )?);
            }
            for tag in &m.tags {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::AddTag {
                        asset_id: asset.id,
                        tag: tag.clone(),
                    },
                )?);
            }
            for entry in m.typed_tags.values() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetTypedTag {
                        asset_id: asset.id,
                        key: entry.key.clone(),
                        value: Some(entry.value.clone()),
                        provenance: entry.provenance.clone(),
                    },
                )?);
            }
            for (key, prov) in &m.rejected_tags {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::SetTypedTag {
                        asset_id: asset.id,
                        key: key.clone(),
                        value: None,
                        provenance: prov.clone(),
                    },
                )?);
            }
            for binding in &asset.locations {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertLocation {
                        asset_id: asset.id,
                        binding: binding.clone(),
                    },
                )?);
            }
            for variant in asset.variants.values() {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertVariant {
                        asset_id: asset.id,
                        variant: variant.clone(),
                    },
                )?);
            }
        }
        for col in self.active_collections() {
            let smart_query = match &col.kind {
                CollectionKind::Smart { query } => Some(query.clone()),
                _ => None,
            };
            events.push(CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertCollection {
                    id: col.id.clone(),
                    name: col.name.clone(),
                    parent_id: col.parent_id.clone(),
                    role: col.role,
                    sort_order: col.sort_order,
                    smart_query,
                },
            )?);
            if let CollectionKind::Static { items } = &col.kind {
                for (idx, item) in items.iter().enumerate() {
                    events.push(CatalogEvent::new(
                        clock.tick(now_ms),
                        CatalogOp::AddCollectionItem {
                            collection_id: col.id.clone(),
                            item: item.clone(),
                            order_key: (idx + 1) as f64,
                        },
                    )?);
                }
            }
        }
        for reg in self.aliases.values() {
            events.push(CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::PromoteAsset {
                    from_id: reg.value.from_id,
                    to_id: reg.value.to_id,
                    reason: reg.value.reason.clone(),
                },
            )?);
        }
        for (sid, ls_crdt) in &self.link_suggestions {
            if let Some(ref prop) = ls_crdt.proposal {
                let mut base = prop.value.clone();
                base.status = LinkSuggestionStatus::Pending;
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::ProposeLinkSuggestion { suggestion: base },
                )?);
            }
            if let Some(ref res) = ls_crdt.resolution
                && res.value != LinkSuggestionStatus::Pending
            {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::ResolveLinkSuggestion {
                        suggestion_id: sid.clone(),
                        status: res.value,
                    },
                )?);
            }
        }
        Ok(events)
    }
}

/// Portable `.mudroom.cat.json` canonical interchange snapshot (`schema_version = 1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalCatalogSnapshot {
    /// Interchange format version (must equal [`CANONICAL_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Optional RFC-3339 export timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported_at: Option<String>,
    /// Embedded CRDT catalog state.
    pub state: CatalogState,
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema_version: u32,
}

impl CanonicalCatalogSnapshot {
    /// Wraps a validated [`CatalogState`] into a `schema_version = 1` interchange snapshot.
    pub fn new(state: CatalogState, exported_at: Option<String>) -> Result<Self> {
        state.validate()?;
        Ok(Self {
            schema_version: CANONICAL_SCHEMA_VERSION,
            exported_at,
            state,
        })
    }

    /// Serializes to compact canonical JSON.
    pub fn to_json(&self) -> Result<String> {
        self.state.validate()?;
        Ok(serde_json::to_string(self)?)
    }

    /// Serializes to human-readable pretty JSON.
    pub fn to_json_pretty(&self) -> Result<String> {
        self.state.validate()?;
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Parses and validates a `.mudroom.cat.json` snapshot, rejecting unsupported schema versions.
    pub fn from_json(json: &str) -> Result<Self> {
        let probe: SchemaProbe = serde_json::from_str(json)?;
        if probe.schema_version != CANONICAL_SCHEMA_VERSION {
            return Err(CatalogError::UnsupportedSchemaVersion(probe.schema_version));
        }
        let snap: Self = serde_json::from_str(json)?;
        snap.state.validate()?;
        Ok(snap)
    }

    /// Writes the canonical interchange snapshot atomically (`temp + fsync + rename`) to `path`.
    pub fn write_to_file(&self, path: &Path) -> Result<()> {
        let json = self.to_json_pretty()?;
        write_atomic(path, json.as_bytes())
    }

    /// Reads and validates a `.mudroom.cat.json` file from disk, enforcing [`DEFAULT_MAX_SNAPSHOT_BYTES`].
    pub fn read_from_file(path: &Path) -> Result<Self> {
        let content = read_limited_string(path, "canonical catalog", DEFAULT_MAX_SNAPSHOT_BYTES)?;
        Self::from_json(&content)
    }
}

/// Encodes events as newline-delimited JSON (one event per line).
pub fn encode_events_ndjson(events: &[CatalogEvent]) -> Result<String> {
    let mut out = String::new();
    for ev in events {
        ev.validate()?;
        out.push_str(&serde_json::to_string(ev)?);
        out.push('\n');
    }
    Ok(out)
}

/// Decodes and validates an actor-sharded NDJSON event stream.
pub fn decode_events_ndjson(ndjson: &str) -> Result<Vec<CatalogEvent>> {
    decode_events_ndjson_with_limit(ndjson, DEFAULT_MAX_NDJSON_BYTES)
}

/// Decodes NDJSON enforcing a custom byte limit `max_bytes`.
pub fn decode_events_ndjson_with_limit(
    ndjson: &str,
    max_bytes: usize,
) -> Result<Vec<CatalogEvent>> {
    if ndjson.len() > max_bytes {
        return Err(CatalogError::PayloadTooLarge {
            kind: "NDJSON".to_owned(),
            bytes: ndjson.len(),
            max_bytes,
        });
    }
    let mut out = Vec::new();
    for (idx, line) in ndjson.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: CatalogEvent = serde_json::from_str(trimmed)
            .map_err(|e| CatalogError::Json(format!("line {}: {e}", idx + 1)))?;
        ev.validate()
            .map_err(|e| CatalogError::Json(format!("line {}: {e}", idx + 1)))?;
        out.push(ev);
    }
    Ok(out)
}

/// Appends a single validated event to `<events_dir>/<actor_id>.ndjson`.
pub fn append_actor_event_ndjson(events_dir: &Path, event: &CatalogEvent) -> Result<PathBuf> {
    event.validate()?;
    fs::create_dir_all(events_dir)?;
    let path = events_dir.join(format!("{}.ndjson", event.ts.actor_id));
    let mut line = serde_json::to_string(event)?;
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(line.as_bytes())?;
    Ok(path)
}

/// Writes an actor's full NDJSON shard atomically (`<events_dir>/<actor_id>.ndjson`).
pub fn write_actor_shard(
    events_dir: &Path,
    actor_id: &ActorId,
    events: &[CatalogEvent],
) -> Result<PathBuf> {
    for ev in events {
        if &ev.ts.actor_id != actor_id {
            return Err(CatalogError::invalid_field(
                "actor_id",
                format!(
                    "event actor '{}' does not match shard '{actor_id}'",
                    ev.ts.actor_id
                ),
            ));
        }
    }
    let payload = encode_events_ndjson(events)?;
    let path = events_dir.join(format!("{actor_id}.ndjson"));
    write_atomic(&path, payload.as_bytes())?;
    Ok(path)
}

/// Reads and decodes all `*.ndjson` actor shards from `events_dir` in deterministic filename order.
pub fn read_actor_shards(events_dir: &Path) -> Result<Vec<CatalogEvent>> {
    if !events_dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(events_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("ndjson") {
            files.push(path);
        }
    }
    files.sort();
    let mut all = Vec::new();
    for path in files {
        let raw = read_limited_string(&path, "NDJSON", DEFAULT_MAX_NDJSON_BYTES)?;
        let mut events = decode_events_ndjson(&raw)?;
        all.append(&mut events);
    }
    Ok(all)
}
