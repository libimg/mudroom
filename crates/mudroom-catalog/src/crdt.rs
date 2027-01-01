use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use mudroom_core::{
    AssetId, CaptureFingerprint, EndpointUri, LocationDef, LocationId, LocationKind, LocationRole,
    LocationTrust, LocationUsageRole, LocationWanted, RelPath, ReplicaKey, ReplicaPresence,
    ReplicaState, WorkspaceDoc, WorkspaceDocKey,
};
use serde::{Deserialize, Serialize};

pub use crate::model::{HlcClock, HlcTimestamp};
use crate::{
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        ActorId, Asset, AssetAlias, AssetKey, AssetMetadata, BatchId, BatchMeta, ClusterId,
        Collection, CollectionId, CollectionKind, CollectionRole, ColorLabel,
        ConflictResolutionChoice, DeleteTagMode, EditDelta, EditRecipe, FaceRegion, Flag,
        GpsCoords, IptcCore, LinkSuggestion, LinkSuggestionStatus, LocationBinding, LocationKey,
        Orientation, PairKey, PersonId, PersonRecord, PublishRecord, PublishSourceTier,
        PublishStatus, Rating, RegionId, RegionKind, RegionRect, RegionSplit, RegionSubject,
        RejectReason, ReplicaEntry, SmartPredicate, TagCollisionPolicy, TagKey, TagPath,
        TagProvenance, TagTreeNode, TagValue, TypedTagEntry, Variant, VariantConflict, VariantId,
        VariantRef,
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

fn set_map_reg<K: Ord, V: PartialEq + Serialize>(
    map: &mut BTreeMap<K, LwwRegister<V>>,
    key: K,
    value: V,
    ts: HlcTimestamp,
) {
    let inc = LwwRegister::new(value, ts);
    match map.get_mut(&key) {
        Some(cur) => cur.merge(inc),
        None => {
            map.insert(key, inc);
        }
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
    pub(crate) fn merge(&mut self, other: &Self) {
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

/// Computes an idempotent deterministic [`VariantId`] for a displaced concurrent edit conflict.
pub fn deterministic_conflict_variant_id(
    original_vid: &VariantId,
    displaced_ts: &HlcTimestamp,
) -> VariantId {
    let input = format!(
        "{}:{}:{}:{}",
        original_vid.as_str(),
        displaced_ts.wall_ms,
        displaced_ts.logical,
        displaced_ts.actor_id.as_str()
    );
    let hex = blake3::hash(input.as_bytes()).to_hex();
    VariantId::parse(&format!("vc-{}", &hex[..16])).expect("valid deterministic variant id")
}

/// Causal Multi-Value Register (MVR) over atomic [`EditRecipe`]s.
///
/// Tracks unsuperseded concurrent `heads` (`len == 1` normally, `len >= 2` only on true
/// concurrent offline edits) plus `superseded` revision timestamps explicitly replaced by `base_revs`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VariantRecipeMvr {
    /// Unsuperseded concurrent tips keyed by their HLC timestamp.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub heads: BTreeMap<HlcTimestamp, EditRecipe>,
    /// Revisions explicitly replaced by a later op's `base_revs`
    /// (prunable on checkpoint GC for revs <= `covered_watermarks[actor_id]`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub superseded: BTreeSet<HlcTimestamp>,
    /// Optional batch IDs associated with active heads.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub head_batches: BTreeMap<HlcTimestamp, BatchId>,
    /// Max HLC of legacy `RemoveVariant { base_revs: [] }` ops (for commutative tombstone ordering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_remove_ts: Option<HlcTimestamp>,
    /// Max HLC per actor among legacy `UpsertVariant { base_revs: [] }` ops ONLY.
    /// Causal ops with non-empty `base_revs` do NOT update this map and never drop unresolved
    /// same-actor conflict heads.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub legacy_max_by_actor: BTreeMap<ActorId, HlcTimestamp>,
}

impl VariantRecipeMvr {
    /// Returns `true` when all MVR fields are empty.
    pub fn is_empty(&self) -> bool {
        self.heads.is_empty()
            && self.superseded.is_empty()
            && self.head_batches.is_empty()
            && self.legacy_remove_ts.is_none()
            && self.legacy_max_by_actor.is_empty()
    }

    /// Returns `true` when any v2 MVR state (active, superseded, or legacy v2 tombstone) was recorded.
    pub fn has_v2_state(&self) -> bool {
        !self.is_empty()
    }

    /// Applies an atomic recipe upsert with causal `base_revs` (idempotent in any replay order).
    pub fn apply_upsert(
        &mut self,
        ts: HlcTimestamp,
        recipe: EditRecipe,
        base_revs: &[HlcTimestamp],
        batch_id: Option<&BatchId>,
        covered_watermarks: &BTreeMap<ActorId, HlcTimestamp>,
    ) {
        for base in base_revs {
            self.superseded.insert(base.clone());
            self.heads.remove(base);
            self.head_batches.remove(base);
        }
        if base_revs.is_empty() {
            // Legacy v1 op without causal parents: maintain per-actor LWW watermark only for
            // legacy un-parented ops so causal ops with explicit `base_revs` never drop unrelated
            // unresolved conflict heads from the same actor.
            match self.legacy_max_by_actor.get_mut(&ts.actor_id) {
                Some(cur) if &ts > cur => *cur = ts.clone(),
                Some(_) => {}
                None => {
                    self.legacy_max_by_actor
                        .insert(ts.actor_id.clone(), ts.clone());
                }
            }
            if let Some(max_ts) = self.legacy_max_by_actor.get(&ts.actor_id) {
                let older_same_actor: Vec<HlcTimestamp> = self
                    .heads
                    .keys()
                    .filter(|hts| hts.actor_id == ts.actor_id && *hts < max_ts)
                    .cloned()
                    .collect();
                for old_ts in older_same_actor {
                    self.superseded.insert(old_ts.clone());
                    self.heads.remove(&old_ts);
                    self.head_batches.remove(&old_ts);
                }
            }
        }
        if self
            .legacy_max_by_actor
            .get(&ts.actor_id)
            .is_some_and(|m| &ts < m)
        {
            self.superseded.insert(ts);
            return;
        }
        if self.legacy_remove_ts.as_ref().is_some_and(|rts| &ts <= rts) {
            self.superseded.insert(ts);
            return;
        }
        if (self.heads.contains_key(&ts)
            || covered_watermarks.get(&ts.actor_id).is_none_or(|w| &ts > w))
            && !self.superseded.contains(&ts)
        {
            self.heads.insert(ts.clone(), recipe);
            if let Some(bid) = batch_id {
                self.head_batches.insert(ts, bid.clone());
            }
        }
    }

    /// Applies a variant removal with causal `base_revs`.
    ///
    /// When `base_revs` is non-empty, ONLY the cited revisions are superseded (so concurrent edits
    /// survive — edit wins over concurrent delete). When `base_revs` is empty (legacy op),
    /// `legacy_remove_ts` advances commutatively and any head with `head_ts <= ts` is superseded.
    pub fn apply_remove(&mut self, ts: &HlcTimestamp, base_revs: &[HlcTimestamp]) {
        if base_revs.is_empty() {
            match &mut self.legacy_remove_ts {
                Some(cur) if ts > cur => *cur = ts.clone(),
                Some(_) => {}
                None => self.legacy_remove_ts = Some(ts.clone()),
            }
            let to_supersede: Vec<HlcTimestamp> = self
                .heads
                .keys()
                .filter(|hts| *hts <= ts)
                .cloned()
                .collect();
            for hts in to_supersede {
                self.superseded.insert(hts.clone());
                self.heads.remove(&hts);
                self.head_batches.remove(&hts);
            }
        } else {
            for base in base_revs {
                self.superseded.insert(base.clone());
                self.heads.remove(base);
                self.head_batches.remove(base);
            }
        }
    }

    /// Merges `other` with state-based checkpoint non-resurrection against `covered_watermarks`.
    pub fn merge_with_watermarks(
        &mut self,
        other: &Self,
        self_covered: &BTreeMap<ActorId, HlcTimestamp>,
        other_covered: &BTreeMap<ActorId, HlcTimestamp>,
    ) {
        self.superseded.extend(other.superseded.iter().cloned());
        if let Some(other_rem) = &other.legacy_remove_ts {
            match &mut self.legacy_remove_ts {
                Some(cur) if other_rem > cur => *cur = other_rem.clone(),
                Some(_) => {}
                None => self.legacy_remove_ts = Some(other_rem.clone()),
            }
        }
        for (actor, other_ts) in &other.legacy_max_by_actor {
            match self.legacy_max_by_actor.get_mut(actor) {
                Some(cur) if other_ts > cur => *cur = other_ts.clone(),
                Some(_) => {}
                None => {
                    self.legacy_max_by_actor
                        .insert(actor.clone(), other_ts.clone());
                }
            }
        }
        let legacy_remove_ts = self.legacy_remove_ts.clone();
        self.heads.retain(|ts, _| {
            (other.heads.contains_key(ts) || other_covered.get(&ts.actor_id).is_none_or(|w| ts > w))
                && !self.superseded.contains(ts)
                && legacy_remove_ts.as_ref().is_none_or(|rts| ts > rts)
                && self
                    .legacy_max_by_actor
                    .get(&ts.actor_id)
                    .is_none_or(|m| ts >= m)
        });
        for (ts, recipe) in &other.heads {
            if self.superseded.contains(ts)
                || legacy_remove_ts.as_ref().is_some_and(|rts| ts <= rts)
                || self
                    .legacy_max_by_actor
                    .get(&ts.actor_id)
                    .is_some_and(|m| ts < m)
            {
                continue;
            }
            if self_covered.get(&ts.actor_id).is_some_and(|w| ts <= w)
                && !self.heads.contains_key(ts)
            {
                continue;
            }
            self.heads
                .entry(ts.clone())
                .or_insert_with(|| recipe.clone());
        }
        for (ts, bid) in &other.head_batches {
            if self.heads.contains_key(ts) {
                self.head_batches
                    .entry(ts.clone())
                    .or_insert_with(|| bid.clone());
            }
        }
        self.head_batches
            .retain(|ts, _| self.heads.contains_key(ts));
    }

    /// Prunes `superseded` entries covered by `covered_watermarks`.
    pub fn prune_covered_superseded(&mut self, covered: &BTreeMap<ActorId, HlcTimestamp>) {
        self.superseded
            .retain(|ts| covered.get(&ts.actor_id).is_none_or(|w| ts > w));
    }

    fn validate(&self) -> Result<()> {
        for recipe in self.heads.values() {
            recipe.validate()?;
        }
        Ok(())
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
    /// Causal atomic recipe Multi-Value Register (`CRDT v2`).
    #[serde(default, skip_serializing_if = "VariantRecipeMvr::is_empty")]
    pub recipe: VariantRecipeMvr,
    /// Legacy pre-v2 `look_profile_id` register (kept for backward-compat deserialization only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub look_profile_id: Option<LwwRegister<Option<String>>>,
    /// Legacy pre-v2 `edit_delta` register (kept for backward-compat deserialization only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_delta: Option<LwwRegister<EditDelta>>,
    /// Legacy per-namespace foreign adjustment passthrough map (for `SetVariantForeignPassthrough` backward compat).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub foreign_passthrough: BTreeMap<String, LwwRegister<Option<String>>>,
}

impl VariantCrdt {
    /// Merges `other` register-wise into `self`.
    pub fn merge_variant(&mut self, other: &Self) {
        let empty = BTreeMap::new();
        self.merge_with_watermarks(other, &empty, &empty);
    }

    pub(crate) fn merge_with_watermarks(
        &mut self,
        other: &Self,
        self_covered: &BTreeMap<ActorId, HlcTimestamp>,
        other_covered: &BTreeMap<ActorId, HlcTimestamp>,
    ) {
        merge_opt_reg(&mut self.active, &other.active);
        merge_opt_reg(&mut self.name, &other.name);
        merge_opt_reg(&mut self.is_master, &other.is_master);
        self.recipe
            .merge_with_watermarks(&other.recipe, self_covered, other_covered);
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
        if !self.recipe.heads.is_empty() {
            return true;
        }
        self.active.as_ref().is_some_and(|r| r.value)
    }

    /// Returns the winning (highest-HLC) active recipe head timestamp, if any.
    pub fn winning_head_ts(&self) -> Option<HlcTimestamp> {
        self.recipe.heads.keys().max().cloned()
    }

    /// Returns all active head timestamps sharing the winning recipe (so identical concurrent edits collapse).
    pub fn winning_base_revs(&self) -> Vec<HlcTimestamp> {
        let Some((win_ts, win_recipe)) = self.recipe.heads.iter().max_by(|(a, _), (b, _)| a.cmp(b))
        else {
            return Vec::new();
        };
        let mut revs: Vec<HlcTimestamp> = self
            .recipe
            .heads
            .iter()
            .filter(|(ts, r)| *ts == win_ts || *r == win_recipe)
            .map(|(ts, _)| ts.clone())
            .collect();
        revs.sort();
        revs
    }

    pub(crate) fn max_ts(&self) -> Option<HlcTimestamp> {
        let mut best: Option<HlcTimestamp> = None;
        for ts in [
            self.active.as_ref().map(|r| &r.ts),
            self.name.as_ref().map(|r| &r.ts),
            self.is_master.as_ref().map(|r| &r.ts),
            self.look_profile_id.as_ref().map(|r| &r.ts),
            self.edit_delta.as_ref().map(|r| &r.ts),
        ]
        .into_iter()
        .flatten()
        .chain(self.foreign_passthrough.values().map(|r| &r.ts))
        .chain(self.recipe.heads.keys())
        {
            if best.as_ref().is_none_or(|b| ts > b) {
                best = Some(ts.clone());
            }
        }
        best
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
        self.recipe.validate()?;
        Ok(())
    }

    fn effective_recipe_for_head(
        &self,
        head_ts: &HlcTimestamp,
        base_recipe: &EditRecipe,
    ) -> EditRecipe {
        let mut effective = base_recipe.clone();
        // Overlay legacy SetVariantForeignPassthrough writes ONLY from the SAME actor newer than
        // `head_ts`, so concurrent actors' foreign adjustments never splice into another actor's grade.
        for (ns, reg) in &self.foreign_passthrough {
            if &reg.ts > head_ts && reg.ts.actor_id == head_ts.actor_id {
                match &reg.value {
                    Some(payload) => {
                        effective
                            .foreign_passthrough
                            .insert(ns.clone(), payload.clone());
                    }
                    None => {
                        effective.foreign_passthrough.remove(ns);
                    }
                }
            }
        }
        effective
    }

    pub(crate) fn resolve_with_conflicts(
        &self,
        asset_id: AssetId,
        id: VariantId,
    ) -> (Option<Variant>, Vec<VariantConflict>) {
        if !self.recipe.heads.is_empty() {
            let Some((win_ts, win_recipe)) =
                self.recipe.heads.iter().max_by(|(a, _), (b, _)| a.cmp(b))
            else {
                return (None, Vec::new());
            };
            let effective_win_recipe = self.effective_recipe_for_head(win_ts, win_recipe);
            let primary = Variant {
                id: id.clone(),
                name: self.name.as_ref().and_then(|r| r.value.clone()),
                is_master: self.is_master.as_ref().map_or(id.is_master(), |r| r.value),
                look_profile_id: effective_win_recipe.look_profile_id.clone(),
                edit_delta: effective_win_recipe.edit_delta.clone(),
                foreign_passthrough: effective_win_recipe.foreign_passthrough.clone(),
            };
            // Deduplicate alternate heads by effective EditRecipe (keeping highest-HLC representative per distinct recipe).
            let mut distinct_alts: Vec<(&HlcTimestamp, EditRecipe)> = Vec::new();
            for (ts, recipe) in self.recipe.heads.iter().rev() {
                if ts == win_ts {
                    continue;
                }
                let eff_alt = self.effective_recipe_for_head(ts, recipe);
                if eff_alt == effective_win_recipe
                    || distinct_alts.iter().any(|(_, r)| *r == eff_alt)
                {
                    continue;
                }
                distinct_alts.push((ts, eff_alt));
            }
            let win_batch = self.recipe.head_batches.get(win_ts).cloned();
            let conflicts = distinct_alts
                .into_iter()
                .map(|(alt_ts, alt_recipe)| VariantConflict {
                    asset_id,
                    variant_id: id.clone(),
                    winning_rev: win_ts.clone(),
                    winning_recipe: effective_win_recipe.clone(),
                    winning_batch_id: win_batch.clone(),
                    conflict_variant_id: deterministic_conflict_variant_id(&id, alt_ts),
                    conflict_rev: alt_ts.clone(),
                    conflict_recipe: alt_recipe,
                    conflict_batch_id: self.recipe.head_batches.get(alt_ts).cloned(),
                })
                .collect();
            return (Some(primary), conflicts);
        }

        if self.recipe.has_v2_state() {
            // In v2, an empty `heads` map means all revisions were removed or pruned by GC;
            // never fall back to legacy `self.active` / `self.edit_delta` ghost registers.
            return (None, Vec::new());
        }

        // Legacy fallback when deserializing pre-v2 VariantCrdt without any `recipe` state.
        if !self.is_active() {
            return (None, Vec::new());
        }
        let foreign_passthrough = self
            .foreign_passthrough
            .iter()
            .filter_map(|(k, r)| r.value.as_ref().map(|v| (k.clone(), v.clone())))
            .collect();
        (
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
            }),
            Vec::new(),
        )
    }
}

/// Per-field CRDT registers for a synced [`LocationDef`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocationDefCrdt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<LwwRegister<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<LwwRegister<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<LwwRegister<LocationKind>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_identity: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_uri: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_actor: Option<LwwRegister<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<LwwRegister<LocationUsageRole>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust: Option<LwwRegister<LocationTrust>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wanted: Option<LwwRegister<LocationWanted>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_copies: Option<LwwRegister<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired: Option<LwwRegister<bool>>,
}

impl LocationDefCrdt {
    pub(crate) fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.active, &other.active);
        merge_opt_reg(&mut self.label, &other.label);
        merge_opt_reg(&mut self.kind, &other.kind);
        merge_opt_reg(&mut self.volume_identity, &other.volume_identity);
        merge_opt_reg(&mut self.canonical_uri, &other.canonical_uri);
        merge_opt_reg(&mut self.owner_actor, &other.owner_actor);
        merge_opt_reg(&mut self.role, &other.role);
        merge_opt_reg(&mut self.trust, &other.trust);
        merge_opt_reg(&mut self.wanted, &other.wanted);
        merge_opt_reg(&mut self.min_copies, &other.min_copies);
        merge_opt_reg(&mut self.retired, &other.retired);
    }

    fn apply(&mut self, def: &LocationDef, ts: &HlcTimestamp) {
        set_reg(&mut self.active, true, ts.clone());
        set_reg(&mut self.label, def.label.clone(), ts.clone());
        set_reg(&mut self.kind, def.kind, ts.clone());
        set_reg(
            &mut self.volume_identity,
            def.volume_identity.clone(),
            ts.clone(),
        );
        set_reg(
            &mut self.canonical_uri,
            def.canonical_uri.clone(),
            ts.clone(),
        );
        set_reg(&mut self.owner_actor, def.owner_actor.clone(), ts.clone());
        set_reg(&mut self.role, def.role, ts.clone());
        set_reg(&mut self.trust, def.trust, ts.clone());
        set_reg(&mut self.wanted, def.wanted.clone(), ts.clone());
        set_reg(&mut self.min_copies, def.min_copies, ts.clone());
        set_reg(&mut self.retired, def.retired, ts.clone());
    }

    fn validate(&self) -> Result<()> {
        if let Some(id) = self.label.as_ref().map(|r| &r.value)
            && (id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control))
        {
            return Err(CatalogError::invalid_field(
                "location_def.label",
                "must be 1..=256 bytes without control characters",
            ));
        }
        if let Some(w) = &self.wanted {
            w.value
                .validate()
                .map_err(|e| CatalogError::invalid_field("location_def.wanted", e.to_string()))?;
        }
        if let Some(mc) = &self.min_copies
            && mc.value > 100
        {
            return Err(CatalogError::invalid_field(
                "location_def.min_copies",
                "must be <= 100",
            ));
        }
        Ok(())
    }

    pub(crate) fn resolve(&self, location_id: LocationId) -> Option<LocationDef> {
        if !self.active.as_ref().is_some_and(|r| r.value) {
            return None;
        }
        let label = self
            .label
            .as_ref()
            .map(|r| r.value.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| location_id.as_str().to_owned());
        Some(LocationDef {
            location_id,
            label,
            kind: self
                .kind
                .as_ref()
                .map_or(LocationKind::LocalDisk, |r| r.value),
            volume_identity: self.volume_identity.as_ref().and_then(|r| r.value.clone()),
            canonical_uri: self.canonical_uri.as_ref().and_then(|r| r.value.clone()),
            owner_actor: self.owner_actor.as_ref().and_then(|r| r.value.clone()),
            role: self
                .role
                .as_ref()
                .map_or(LocationUsageRole::WorkingStore, |r| r.value),
            trust: self
                .trust
                .as_ref()
                .map_or(LocationTrust::Trusted, |r| r.value),
            wanted: self
                .wanted
                .as_ref()
                .map_or_else(LocationWanted::default, |r| r.value.clone()),
            min_copies: self.min_copies.as_ref().map_or(1, |r| r.value),
            retired: self.retired.as_ref().is_some_and(|r| r.value),
        })
    }
}

fn is_secret_json_key(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    if k.ends_with("_env") || k.ends_with("_var") {
        return false;
    }
    let norm = k.replace(['_', '-'], "");
    matches!(
        norm.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "apikey"
            | "privatekey"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "clientsecret"
            | "secretaccesskey"
            | "authorization"
    ) || norm.ends_with("token")
        || norm.ends_with("secret")
        || norm.ends_with("password")
        || norm.ends_with("passwd")
        || norm.ends_with("apikey")
        || norm.ends_with("privatekey")
}

fn validate_json_value_secret_free(val: &serde_json::Value) -> Result<()> {
    match val {
        serde_json::Value::String(s) => mudroom_core::validate_workspace_doc_secret_free(s)
            .map_err(|e| CatalogError::invalid_field("workspace_doc.payload_json", e.to_string())),
        serde_json::Value::Array(arr) => {
            for item in arr {
                validate_json_value_secret_free(item)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if is_secret_json_key(k)
                    && let serde_json::Value::String(s) = v
                    && !s.trim().is_empty()
                    && !s.trim().eq_ignore_ascii_case("[REDACTED]")
                {
                    return Err(CatalogError::invalid_field(
                        "workspace_doc.payload_json",
                        format!("must not store raw secret under key '{k}'"),
                    ));
                }
                validate_json_value_secret_free(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates a schema-opaque [`WorkspaceDoc`] (key bounds, `<= 256 KiB` cap, valid JSON, secret-free).
pub fn validate_workspace_doc_fields(
    namespace: &str,
    doc_id: &str,
    schema_version: u32,
    payload_json: &str,
) -> Result<()> {
    let doc = WorkspaceDoc {
        namespace: namespace.to_owned(),
        doc_id: doc_id.to_owned(),
        schema_version,
        payload_json: payload_json.to_owned(),
    };
    doc.validate()
        .map_err(|e| CatalogError::invalid_field("workspace_doc", e.to_string()))?;
    let parsed: serde_json::Value = serde_json::from_str(payload_json)?;
    validate_json_value_secret_free(&parsed)?;
    Ok(())
}

/// Atomic `(schema_version, payload_json)` value stored in [`WorkspaceDocCrdt`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDocPayload {
    pub schema_version: u32,
    pub payload_json: String,
}

/// Per-document LWW CRDT state for a schema-opaque [`WorkspaceDoc`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceDocCrdt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<LwwRegister<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<LwwRegister<WorkspaceDocPayload>>,
}

impl WorkspaceDocCrdt {
    fn prune_tombstoned_doc(&mut self) {
        if let (Some(active), Some(doc)) = (&self.active, &self.doc)
            && !active.value
            && active.ts > doc.ts
        {
            self.doc = None;
        }
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.active, &other.active);
        merge_opt_reg(&mut self.doc, &other.doc);
        self.prune_tombstoned_doc();
    }

    fn apply_upsert(&mut self, schema_version: u32, payload_json: String, ts: &HlcTimestamp) {
        set_reg(&mut self.active, true, ts.clone());
        set_reg(
            &mut self.doc,
            WorkspaceDocPayload {
                schema_version,
                payload_json,
            },
            ts.clone(),
        );
        self.prune_tombstoned_doc();
    }

    fn apply_remove(&mut self, ts: &HlcTimestamp) {
        set_reg(&mut self.active, false, ts.clone());
        self.prune_tombstoned_doc();
    }

    fn validate(&self, key: &WorkspaceDocKey) -> Result<()> {
        key.validate()
            .map_err(|e| CatalogError::invalid_field("workspace_doc", e.to_string()))?;
        if let Some(ref reg) = self.doc {
            validate_workspace_doc_fields(
                &key.namespace,
                &key.doc_id,
                reg.value.schema_version,
                &reg.value.payload_json,
            )?;
        }
        Ok(())
    }

    /// Resolves the active [`WorkspaceDoc`] and its LWW timestamp in UTC unix ms.
    pub fn resolve(&self, key: &WorkspaceDocKey) -> Option<(WorkspaceDoc, i64)> {
        if !self.active.as_ref().is_some_and(|r| r.value) {
            return None;
        }
        let reg = self.doc.as_ref()?;
        Some((
            WorkspaceDoc {
                namespace: key.namespace.clone(),
                doc_id: key.doc_id.clone(),
                schema_version: reg.value.schema_version,
                payload_json: reg.value.payload_json.clone(),
            },
            reg.ts.wall_ms,
        ))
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
    /// Synced multi-path replica ledger keyed by `(location_id, rel_path)`.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub replicas: BTreeMap<ReplicaKey, LwwRegister<ReplicaState>>,
    /// Non-destructive edit variants keyed by [`VariantId`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<VariantId, VariantCrdt>,
    /// Face/subject regions keyed by [`RegionId`] with split `auto_reg` / `human_reg` registers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub face_regions: BTreeMap<RegionId, FaceRegionCrdt>,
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

/// Auto-detected face/region proposal stored in [`FaceRegionCrdt::auto_reg`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoRegionProposal {
    /// Normalized region rectangle.
    pub rect: RegionRect,
    /// Region kind.
    #[serde(default)]
    pub kind: RegionKind,
    /// Proposed subject (`Cluster` or `Named`).
    pub subject: RegionSubject,
    /// Optional cached display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Model identifier.
    pub model: String,
    /// Model version string.
    pub model_version: String,
    /// Confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Optional 5-point landmarks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector_landmarks: Option<[f32; 10]>,
}

impl AutoRegionProposal {
    fn validate(&self) -> Result<()> {
        self.rect.validate()?;
        TagProvenance::Auto {
            model: self.model.clone(),
            model_version: self.model_version.clone(),
            confidence: self.confidence,
        }
        .validate()?;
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

/// Human-curated face region state or region-wide tombstone stored in [`FaceRegionCrdt::human_reg`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HumanRegionState {
    /// Explicitly assigned or confirmed by a human actor.
    Assigned {
        /// Optional normalized region rectangle override (`None` falls back lazily to `auto_reg`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rect: Option<RegionRect>,
        /// Optional region kind override (`None` falls back lazily to `auto_reg` / `Face`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<RegionKind>,
        /// Subject assignment.
        subject: RegionSubject,
        /// Optional cached display name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// Acting user/device.
        actor_id: ActorId,
        /// Optional landmarks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detector_landmarks: Option<[f32; 10]>,
    },
    /// Region-wide tombstone (`NotAFace` or `IgnoredCluster`).
    Rejected {
        /// Optional normalized region rectangle (`None` falls back lazily to `auto_reg`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rect: Option<RegionRect>,
        /// Optional region kind (`None` falls back lazily to `auto_reg`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<RegionKind>,
        /// Acting user/device.
        actor_id: ActorId,
        /// Rejection reason.
        reason: RejectReason,
    },
}

impl HumanRegionState {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Assigned {
                rect,
                detector_landmarks,
                ..
            } => {
                if let Some(r) = rect {
                    r.validate()?;
                }
                if let Some(lm) = detector_landmarks
                    && lm.iter().any(|v| !v.is_finite())
                {
                    return Err(CatalogError::invalid_field(
                        "face_region.detector_landmarks",
                        "landmarks must be finite",
                    ));
                }
                Ok(())
            }
            Self::Rejected { rect, reason, .. } => {
                if let Some(r) = rect {
                    r.validate()?;
                }
                reason.validate()
            }
        }
    }
}

/// Per-person approval/rejection register on a single face region (`WrongPerson` suppression).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PersonDecision {
    /// Human confirmed this person in this region.
    Approved,
    /// Human rejected this person (`WrongPerson`) in this region.
    Rejected {
        /// Acting user/device.
        actor_id: ActorId,
        /// Rejection reason.
        reason: RejectReason,
    },
}

impl PersonDecision {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Approved => Ok(()),
            Self::Rejected { reason, .. } => reason.validate(),
        }
    }
}

/// Commutative CRDT container for a single [`FaceRegion`] (`Human | Rejected > Auto`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FaceRegionCrdt {
    /// Background detector/clustering register (`Auto` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_reg: Option<LwwRegister<AutoRegionProposal>>,
    /// Human assignment or region-wide tombstone register (`Human` / `NotAFace` / `IgnoredCluster`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub human_reg: Option<LwwRegister<HumanRegionState>>,
    /// Per-person suppression/approval registers (`WrongPerson(person_id)`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub person_decisions: BTreeMap<PersonId, LwwRegister<PersonDecision>>,
}

impl FaceRegionCrdt {
    /// Merges `other` register-wise into `self` (associative, commutative, idempotent).
    pub fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.auto_reg, &other.auto_reg);
        merge_opt_reg(&mut self.human_reg, &other.human_reg);
        for (pid, reg) in &other.person_decisions {
            match self.person_decisions.get_mut(pid) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.person_decisions.insert(pid.clone(), reg.clone());
                }
            }
        }
    }

    fn validate(&self) -> Result<()> {
        if let Some(a) = &self.auto_reg {
            a.value.validate()?;
        }
        if let Some(h) = &self.human_reg {
            h.value.validate()?;
        }
        for dec in self.person_decisions.values() {
            dec.value.validate()?;
        }
        Ok(())
    }

    fn resolve_auto_only(&self, id: &RegionId) -> Option<FaceRegion> {
        let a_reg = self.auto_reg.as_ref()?;
        let a = &a_reg.value;
        let suppressed_subject = match &a.subject {
            RegionSubject::Named(pid) => self
                .person_decisions
                .get(pid)
                .is_some_and(|dec| matches!(dec.value, PersonDecision::Rejected { .. })),
            _ => false,
        };
        let subject = if suppressed_subject {
            RegionSubject::Unassigned
        } else {
            a.subject.clone()
        };
        let display_name = if suppressed_subject {
            None
        } else {
            a.display_name.clone()
        };
        Some(FaceRegion {
            id: id.clone(),
            rect: a.rect,
            kind: a.kind.clone(),
            subject,
            display_name,
            provenance: TagProvenance::Auto {
                model: a.model.clone(),
                model_version: a.model_version.clone(),
                confidence: a.confidence,
            },
            detector_landmarks: a.detector_landmarks,
        })
    }

    fn is_person_rejected_canonical(
        &self,
        state: &CatalogState,
        canon_pid: &PersonId,
        human_ts: Option<&HlcTimestamp>,
    ) -> bool {
        let mut latest_reject: Option<&HlcTimestamp> = None;
        let mut latest_approve: Option<&HlcTimestamp> = None;
        for (dec_pid, dec_reg) in &self.person_decisions {
            if state.resolve_person_id(dec_pid) != *canon_pid {
                continue;
            }
            match dec_reg.value {
                PersonDecision::Rejected { .. } => {
                    if latest_reject.is_none_or(|b| &dec_reg.ts > b) {
                        latest_reject = Some(&dec_reg.ts);
                    }
                }
                PersonDecision::Approved => {
                    if latest_approve.is_none_or(|b| &dec_reg.ts > b) {
                        latest_approve = Some(&dec_reg.ts);
                    }
                }
            }
        }
        let Some(rej_ts) = latest_reject else {
            return false;
        };
        if let Some(hts) = human_ts
            && rej_ts <= hts
        {
            return false;
        }
        latest_approve.is_none_or(|app_ts| app_ts <= rej_ts)
    }

    fn resolve_with_shadow(&self, id: &RegionId) -> (Option<FaceRegion>, Option<RegionRect>, bool) {
        let full_frame = RegionRect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        };
        let auto_rect = self.auto_reg.as_ref().map(|a| a.value.rect);
        let auto_kind = self.auto_reg.as_ref().map(|a| a.value.kind.clone());
        let auto_lm = self
            .auto_reg
            .as_ref()
            .and_then(|a| a.value.detector_landmarks);

        if let Some(h_reg) = &self.human_reg {
            match &h_reg.value {
                HumanRegionState::Rejected { rect, .. } => {
                    return (None, rect.or(auto_rect), true);
                }
                HumanRegionState::Assigned {
                    rect,
                    kind,
                    subject,
                    display_name,
                    actor_id,
                    detector_landmarks,
                } => {
                    let suppressed = match subject {
                        RegionSubject::Named(pid) => {
                            self.person_decisions.get(pid).is_some_and(|dec| {
                                matches!(dec.value, PersonDecision::Rejected { .. })
                                    && dec.ts > h_reg.ts
                            })
                        }
                        _ => false,
                    };
                    if !suppressed {
                        let resolved_rect = rect.or(auto_rect).unwrap_or(full_frame);
                        let resolved_kind = kind.clone().or(auto_kind).unwrap_or(RegionKind::Face);
                        let resolved_lm = (*detector_landmarks).or(auto_lm);
                        return (
                            Some(FaceRegion {
                                id: id.clone(),
                                rect: resolved_rect,
                                kind: resolved_kind,
                                subject: subject.clone(),
                                display_name: display_name.clone(),
                                provenance: TagProvenance::Human {
                                    actor_id: actor_id.clone(),
                                },
                                detector_landmarks: resolved_lm,
                            }),
                            Some(resolved_rect),
                            true,
                        );
                    }
                }
            }
        }

        if let Some(reg) = self.resolve_auto_only(id) {
            return (Some(reg), None, false);
        }

        (None, None, false)
    }
}

/// Per-field CRDT state for a canonical [`PersonRecord`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonCrdt {
    /// Existence register.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<LwwRegister<bool>>,
    /// Display name register.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<LwwRegister<String>>,
    /// Cover face avatar region register.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_region: Option<LwwRegister<Option<(AssetId, RegionId)>>>,
    /// Hidden flag register.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<LwwRegister<bool>>,
    /// Merge redirect (`alias_of`) register.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<LwwRegister<Option<PersonId>>>,
}

impl PersonCrdt {
    /// Merges `other` register-wise into `self`.
    pub fn merge(&mut self, other: &Self) {
        merge_opt_reg(&mut self.active, &other.active);
        merge_opt_reg(&mut self.display_name, &other.display_name);
        merge_opt_reg(&mut self.cover_region, &other.cover_region);
        merge_opt_reg(&mut self.hidden, &other.hidden);
        merge_opt_reg(&mut self.alias_of, &other.alias_of);
    }

    fn validate(&self) -> Result<()> {
        if let Some(dn) = &self.display_name
            && (dn.value.trim().is_empty()
                || dn.value.len() > 256
                || dn.value.chars().any(char::is_control))
        {
            return Err(CatalogError::invalid_field(
                "person.display_name",
                "must be 1..=256 bytes without control characters",
            ));
        }
        Ok(())
    }

    pub(crate) fn resolve(&self, id: PersonId) -> Option<PersonRecord> {
        if !self.active.as_ref().is_some_and(|r| r.value) {
            return None;
        }
        let display_name = self
            .display_name
            .as_ref()
            .map_or_else(|| id.to_string(), |r| r.value.clone());
        Some(PersonRecord {
            id,
            display_name,
            cover_region: self.cover_region.as_ref().and_then(|r| r.value.clone()),
            hidden: self.hidden.as_ref().is_some_and(|r| r.value),
            alias_of: self.alias_of.as_ref().and_then(|r| r.value.clone()),
        })
    }
}

/// Composite key identifying a [`PublishRecord`] in `CatalogState::publish_records`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PublishKey {
    /// Target identifier.
    pub target_id: String,
    /// Optional scope isolation identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    /// Target asset ID.
    pub asset_id: AssetId,
    /// Target variant ID.
    pub variant_id: VariantId,
}

impl Ord for PublishKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.target_id
            .cmp(&other.target_id)
            .then_with(|| self.scope_id.cmp(&other.scope_id))
            .then_with(|| self.asset_id.0.as_bytes().cmp(other.asset_id.0.as_bytes()))
            .then_with(|| self.variant_id.cmp(&other.variant_id))
    }
}

impl PartialOrd for PublishKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Asset CRDT fields continued:
impl AssetCrdt {
    fn is_active(&self) -> bool {
        self.active.as_ref().is_some_and(|r| r.value)
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        let empty = BTreeMap::new();
        self.merge_with_watermarks(other, &empty, &empty);
    }

    pub(crate) fn merge_with_watermarks(
        &mut self,
        other: &Self,
        self_covered: &BTreeMap<ActorId, HlcTimestamp>,
        other_covered: &BTreeMap<ActorId, HlcTimestamp>,
    ) {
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
        for (k, reg) in &other.replicas {
            match self.replicas.get_mut(k) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.replicas.insert(k.clone(), reg.clone());
                }
            }
        }
        self.merge_variants_with_watermarks(other, self_covered, other_covered);
        for (rid, fc) in &other.face_regions {
            match self.face_regions.get_mut(rid) {
                Some(cur) => cur.merge(fc),
                None => {
                    self.face_regions.insert(rid.clone(), fc.clone());
                }
            }
        }
    }

    fn merge_variants_with_watermarks(
        &mut self,
        other: &Self,
        self_covered: &BTreeMap<ActorId, HlcTimestamp>,
        other_covered: &BTreeMap<ActorId, HlcTimestamp>,
    ) {
        let empty_vc = VariantCrdt::default();
        for (vid, cur) in &mut self.variants {
            let other_vc = other.variants.get(vid).unwrap_or(&empty_vc);
            cur.merge_with_watermarks(other_vc, self_covered, other_covered);
        }
        for (vid, other_vc) in &other.variants {
            if !self.variants.contains_key(vid) {
                let mut merged = VariantCrdt::default();
                merged.merge_with_watermarks(other_vc, self_covered, other_covered);
                if !merged.recipe.is_empty()
                    || merged.active.is_some()
                    || merged.edit_delta.is_some()
                    || !merged.foreign_passthrough.is_empty()
                {
                    self.variants.insert(vid.clone(), merged);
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
        for reg in self.replicas.values() {
            reg.value
                .validate()
                .map_err(|e| CatalogError::invalid_field("replica", e.to_string()))?;
        }
        for v in self.variants.values() {
            v.validate()?;
        }
        for tc in self.typed_tags.values() {
            tc.validate()?;
        }
        for fc in self.face_regions.values() {
            fc.validate()?;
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
        let replicas: Vec<ReplicaEntry> = self
            .replicas
            .iter()
            .map(|(k, r)| ReplicaEntry {
                location_id: k.location_id.clone(),
                rel_path: k.rel_path.clone(),
                state: r.value.clone(),
            })
            .collect();
        let mut variants: BTreeMap<VariantId, Variant> = BTreeMap::new();
        let mut variant_conflicts: Vec<VariantConflict> = Vec::new();
        for (vid, vc) in &self.variants {
            let (primary, conflicts) = vc.resolve_with_conflicts(id, vid.clone());
            if let Some(v) = primary {
                variants.insert(vid.clone(), v);
            }
            variant_conflicts.extend(conflicts);
        }
        for c in &variant_conflicts {
            variants
                .entry(c.conflict_variant_id.clone())
                .or_insert_with(|| {
                    Variant::from_recipe(
                        c.conflict_variant_id.clone(),
                        Some(format!("Conflict ({})", c.conflict_rev.actor_id)),
                        false,
                        c.conflict_recipe.clone(),
                    )
                });
        }
        let mut human_shadow_rects: Vec<RegionRect> = Vec::new();
        let mut resolved_regions: Vec<(FaceRegion, bool)> = Vec::new();
        for (rid, fc) in &self.face_regions {
            let (region_opt, shadow_opt, is_human) = fc.resolve_with_shadow(rid);
            if let Some(sr) = shadow_opt {
                human_shadow_rects.push(sr);
            }
            if let Some(reg) = region_opt {
                resolved_regions.push((reg, is_human));
            }
        }
        let face_regions: Vec<FaceRegion> = resolved_regions
            .into_iter()
            .filter(|(reg, is_human)| {
                if *is_human {
                    true
                } else {
                    !human_shadow_rects.iter().any(|hr| reg.rect.iou(hr) >= 0.50)
                }
            })
            .map(|(reg, _)| reg)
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
                face_regions,
            },
            locations,
            replicas,
            variants,
            variant_conflicts,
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

    pub(crate) fn merge(&mut self, other: &Self) {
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
    /// Binds or updates a physical replica location for an asset (legacy URI-keyed op).
    UpsertLocation {
        /// Target asset ID.
        asset_id: AssetId,
        /// Physical binding.
        binding: LocationBinding,
    },
    /// Removes (tombstones) a physical replica location binding (legacy URI-keyed op).
    RemoveLocation {
        /// Target asset ID.
        asset_id: AssetId,
        /// Location key `(endpoint_uri, rel_path)`.
        key: LocationKey,
    },
    /// Creates or updates a synced [`LocationDef`] in the library location registry.
    UpsertLocationDef {
        /// Synced location definition.
        def: LocationDef,
    },
    /// Tombstones a synced [`LocationDef`].
    RemoveLocationDef {
        /// Location identifier.
        location_id: LocationId,
    },
    /// Creates or updates a synced replica entry keyed by `(asset_id, location_id, rel_path)`.
    UpsertReplica {
        /// Target asset ID.
        asset_id: AssetId,
        /// Replica key `(location_id, rel_path)`.
        key: ReplicaKey,
        /// Replica availability, verification, and sidecar state.
        replica: ReplicaState,
    },
    /// Marks a synced replica entry as `Dead` (e.g. deleted or moved to `moved_to`).
    RemoveReplica {
        /// Target asset ID.
        asset_id: AssetId,
        /// Replica key `(location_id, rel_path)`.
        key: ReplicaKey,
        /// Optional relative path this replica moved to on the same location.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        moved_to: Option<RelPath>,
    },
    /// Creates or updates a non-destructive edit variant on an asset with causal `base_revs`.
    UpsertVariant {
        /// Target asset ID.
        asset_id: AssetId,
        /// Variant payload.
        variant: Variant,
        /// Causal parent head revisions superseded by this edit.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        base_revs: Vec<HlcTimestamp>,
    },
    /// Tombstones a virtual-copy variant with causal `base_revs`.
    RemoveVariant {
        /// Target asset ID.
        asset_id: AssetId,
        /// Variant ID.
        variant_id: VariantId,
        /// Causal parent head revisions superseded by this delete.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        base_revs: Vec<HlcTimestamp>,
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
    /// Records audit metadata and pre-batch variant snapshots for an atomic `batch_id`.
    RecordBatchMeta {
        /// Batch metadata and prior states.
        meta: BatchMeta,
    },
    /// Upserts a face/subject region (`Auto` proposal or `Human` annotation) on an asset.
    UpsertFaceRegion {
        /// Target asset ID.
        asset_id: AssetId,
        /// Face region payload.
        region: FaceRegion,
    },
    /// Assigns a face region to a canonical person (`Human` precedence).
    AssignRegionPerson {
        /// Target asset ID.
        asset_id: AssetId,
        /// Target region ID.
        region_id: RegionId,
        /// Assigned person ID.
        person_id: PersonId,
    },
    /// Rejects a face region (`NotAFace` / `IgnoredCluster`) or suppresses a specific person (`WrongPerson`).
    RejectRegion {
        /// Target asset ID.
        asset_id: AssetId,
        /// Target region ID.
        region_id: RegionId,
        /// Rejection reason.
        reason: RejectReason,
    },
    /// Creates or updates fields on a [`PersonRecord`] via independent `LwwRegister`s.
    UpsertPerson {
        /// Person ID.
        person_id: PersonId,
        /// Optional display name update.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// Optional cover region update (`Some(None)` clears).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cover_region: Option<Option<(AssetId, RegionId)>>,
        /// Optional hidden toggle.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hidden: Option<bool>,
    },
    /// Binds an unnamed face cluster to a person and promotes listed regions atomically.
    NameCluster {
        /// Cluster ID.
        cluster_id: ClusterId,
        /// Target person ID.
        person_id: PersonId,
        /// Person display name.
        display_name: String,
        /// Region references promoted to `Human` `Named(person_id)`.
        region_refs: Vec<(AssetId, RegionId)>,
    },
    /// Redirects `source_id` to `target_id` (`alias_of`) with cycle-breaking resolution.
    MergePersons {
        /// Retired/source person ID.
        source_id: PersonId,
        /// Canonical target person ID.
        target_id: PersonId,
    },
    /// Splits outlier face regions out to a new person, recording `WrongPerson` on `from_person_id`.
    SplitFacesToPerson {
        /// Regions to split out.
        splits: Vec<RegionSplit>,
        /// Newly created person ID.
        new_person_id: PersonId,
        /// Display name for `new_person_id`.
        display_name: String,
    },
    /// Hides or unhides an unnamed cluster (`IgnoredCluster`).
    DismissCluster {
        /// Cluster ID.
        cluster_id: ClusterId,
        /// Whether the cluster is hidden.
        hidden: bool,
    },
    /// Records non-secret publish provenance (`PublishRecord` + `published|<target>` KV tag).
    RecordPublish {
        /// Publish record payload.
        record: PublishRecord,
    },
    /// Marks a previously published `(target_id, scope_id, asset_id, variant_id)` as retracted.
    RetractPublish {
        /// Target identifier.
        target_id: String,
        /// Optional scope isolation identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_id: Option<String>,
        /// Published asset ID.
        asset_id: AssetId,
        /// Published variant ID.
        variant_id: VariantId,
        /// Retract timestamp in UTC unix ms.
        retracted_at_ms: i64,
    },
    /// Upserts a schema-opaque, namespaced LWW [`WorkspaceDoc`] (saved views, presets, tabs).
    UpsertWorkspaceDoc {
        /// Document namespace (e.g. `"view.saved"`, `"view.tabs"`, `"view.publish_preset"`).
        namespace: String,
        /// Document ID within `namespace`.
        doc_id: String,
        /// Client-owned schema version (`>= 1`).
        schema_version: u32,
        /// Valid secret-free JSON payload (`<= 256 KiB`).
        payload_json: String,
    },
    /// Tombstones a [`WorkspaceDoc`] by `(namespace, doc_id)`.
    RemoveWorkspaceDoc {
        /// Document namespace.
        namespace: String,
        /// Document ID.
        doc_id: String,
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
            Self::UpsertLocationDef { def } => {
                let mut copy = def.clone();
                copy.validate()
                    .map_err(|e| CatalogError::invalid_field("location_def", e.to_string()))
            }
            Self::UpsertReplica { replica, .. } => replica
                .validate()
                .map_err(|e| CatalogError::invalid_field("replica", e.to_string())),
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
            Self::RecordBatchMeta { meta } => meta.validate(),
            Self::UpsertFaceRegion { region, .. } => region.validate(),
            Self::RejectRegion { reason, .. } => reason.validate(),
            Self::UpsertPerson {
                display_name: Some(dn),
                ..
            } => {
                if dn.trim().is_empty() || dn.len() > 256 || dn.chars().any(char::is_control) {
                    return Err(CatalogError::invalid_field(
                        "person.display_name",
                        "must be 1..=256 bytes without control characters",
                    ));
                }
                Ok(())
            }
            Self::NameCluster { display_name, .. }
            | Self::SplitFacesToPerson { display_name, .. } => {
                if display_name.trim().is_empty()
                    || display_name.len() > 256
                    || display_name.chars().any(char::is_control)
                {
                    return Err(CatalogError::invalid_field(
                        "person.display_name",
                        "must be 1..=256 bytes without control characters",
                    ));
                }
                Ok(())
            }
            Self::RecordPublish { record } => record.validate(),
            Self::RetractPublish { target_id, .. } => {
                if target_id.trim().is_empty()
                    || target_id.len() > 256
                    || target_id.chars().any(char::is_control)
                {
                    return Err(CatalogError::invalid_field(
                        "publish_record.target_id",
                        "must be 1..=256 bytes without control characters",
                    ));
                }
                Ok(())
            }
            Self::UpsertWorkspaceDoc {
                namespace,
                doc_id,
                schema_version,
                payload_json,
            } => validate_workspace_doc_fields(namespace, doc_id, *schema_version, payload_json),
            Self::RemoveWorkspaceDoc { namespace, doc_id } => {
                WorkspaceDocKey::new(namespace.clone(), doc_id.clone())
                    .map(|_| ())
                    .map_err(|e| CatalogError::invalid_field("workspace_doc", e.to_string()))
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
    /// Optional bulk-edit batch grouping identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<BatchId>,
    /// Mutation payload.
    #[serde(flatten)]
    pub op: CatalogOp,
}

impl CatalogEvent {
    /// Constructs and validates a [`CatalogEvent`].
    pub fn new(ts: HlcTimestamp, op: CatalogOp) -> Result<Self> {
        op.validate()?;
        Ok(Self {
            ts,
            batch_id: None,
            op,
        })
    }

    /// Constructs and validates a [`CatalogEvent`] tagged with `batch_id`.
    pub fn with_batch(ts: HlcTimestamp, batch_id: BatchId, op: CatalogOp) -> Result<Self> {
        op.validate()?;
        Ok(Self {
            ts,
            batch_id: Some(batch_id),
            op,
        })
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
    /// Canonical people entities keyed by [`PersonId`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub people: BTreeMap<PersonId, PersonCrdt>,
    /// Cluster-to-person bindings (`ClusterId -> Option<PersonId>`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cluster_bindings: BTreeMap<ClusterId, LwwRegister<Option<PersonId>>>,
    /// Hidden cluster tombstones (`IgnoredCluster`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cluster_hidden: BTreeMap<ClusterId, LwwRegister<bool>>,
    /// Recorded bulk edit batch metadata keyed by [`BatchId`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub batches: BTreeMap<BatchId, LwwRegister<BatchMeta>>,
    /// Non-secret publish provenance records keyed by `(target_id, scope_id, asset_id, variant_id)`.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub publish_records: BTreeMap<PublishKey, LwwRegister<PublishRecord>>,
    /// Order-independent publish retraction timestamps keyed by `(target_id, scope_id, asset_id, variant_id)`.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub publish_retracts: BTreeMap<PublishKey, LwwRegister<i64>>,
    /// Highest observed [`HlcTimestamp`] per [`BatchId`] (preserved across log compaction for `undo-batch`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub batch_max_ts: BTreeMap<BatchId, HlcTimestamp>,
    /// Synced storage location definitions keyed by stable [`LocationId`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub locations: BTreeMap<LocationId, LocationDefCrdt>,
    /// Synced schema-opaque workspace documents keyed by `(namespace, doc_id)`.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "serde_map_entries"
    )]
    pub workspace_docs: BTreeMap<WorkspaceDocKey, WorkspaceDocCrdt>,
    /// Highest observed [`HlcTimestamp`] per actor.
    #[serde(default)]
    pub actor_watermarks: BTreeMap<ActorId, HlcTimestamp>,
    /// Contiguous per-actor HLC watermarks covered by a compacted checkpoint (used for
    /// state-based checkpoint-merge non-resurrection of pruned `superseded` variant heads).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub covered_watermarks: BTreeMap<ActorId, HlcTimestamp>,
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
            people: BTreeMap::new(),
            cluster_bindings: BTreeMap::new(),
            cluster_hidden: BTreeMap::new(),
            batches: BTreeMap::new(),
            publish_records: BTreeMap::new(),
            publish_retracts: BTreeMap::new(),
            batch_max_ts: BTreeMap::new(),
            locations: BTreeMap::new(),
            workspace_docs: BTreeMap::new(),
            actor_watermarks: BTreeMap::new(),
            covered_watermarks: BTreeMap::new(),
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
        for p in self.people.values() {
            p.validate()?;
        }
        for b in self.batches.values() {
            b.value.validate()?;
        }
        for pr in self.publish_records.values() {
            pr.value.validate()?;
        }
        for l in self.locations.values() {
            l.validate()?;
        }
        for (wk, wc) in &self.workspace_docs {
            wc.validate(wk)?;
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
        for (actor, ts) in &self.covered_watermarks {
            if actor != &ts.actor_id {
                return Err(CatalogError::invalid_field(
                    "covered_watermarks",
                    format!(
                        "covered watermark key '{actor}' does not match timestamp actor '{}'",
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
        if let Some(ref bid) = event.batch_id {
            match self.batch_max_ts.get_mut(bid) {
                Some(cur) if &event.ts > cur => *cur = event.ts.clone(),
                Some(_) => {}
                None => {
                    self.batch_max_ts.insert(bid.clone(), event.ts.clone());
                }
            }
        }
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
            CatalogOp::UpsertLocationDef { def } => {
                let mut norm = def.clone();
                norm.validate()
                    .map_err(|e| CatalogError::invalid_field("location_def", e.to_string()))?;
                let lc = self.locations.entry(norm.location_id.clone()).or_default();
                lc.apply(&norm, &ts);
            }
            CatalogOp::RemoveLocationDef { location_id } => {
                let lc = self.locations.entry(location_id.clone()).or_default();
                set_reg(&mut lc.active, false, ts);
            }
            CatalogOp::UpsertReplica {
                asset_id,
                key,
                replica,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                set_map_reg(&mut a.replicas, key.clone(), replica.clone(), ts);
            }
            CatalogOp::RemoveReplica {
                asset_id,
                key,
                moved_to,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let dead = ReplicaState {
                    role: LocationRole::Original,
                    presence: ReplicaPresence::Dead,
                    byte_len: None,
                    mtime_ns: None,
                    last_seen_ms: None,
                    last_verified_ms: None,
                    verified_by: None,
                    moved_to: moved_to.clone(),
                    sidecar_path: None,
                    sidecar_blake3: None,
                };
                set_map_reg(&mut a.replicas, key.clone(), dead, ts);
            }
            CatalogOp::UpsertVariant {
                asset_id,
                variant,
                base_revs,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let covered = self.covered_watermarks.clone();
                let batch_id = event.batch_id.clone();
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                let vc = a.variants.entry(variant.id.clone()).or_default();
                set_reg(&mut vc.name, variant.name.clone(), ts.clone());
                set_reg(&mut vc.is_master, variant.is_master, ts.clone());
                vc.recipe.apply_upsert(
                    ts,
                    variant.recipe(),
                    base_revs,
                    batch_id.as_ref(),
                    &covered,
                );
            }
            CatalogOp::RemoveVariant {
                asset_id,
                variant_id,
                base_revs,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let vc = a.variants.entry(variant_id.clone()).or_default();
                vc.recipe.apply_remove(&ts, base_revs);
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
            CatalogOp::RecordBatchMeta { meta } => {
                let bid = meta.batch_id.clone();
                let mut normalized = meta.clone();
                for pv in &mut normalized.prior_variants {
                    pv.asset_id = self.resolve_alias_id(pv.asset_id);
                }
                for pf in &mut normalized.prior_asset_fields {
                    pf.asset_id = self.resolve_alias_id(pf.asset_id);
                }
                let inc = LwwRegister::new(normalized, ts);
                match self.batches.get_mut(&bid) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        self.batches.insert(bid, inc);
                    }
                }
            }
            CatalogOp::UpsertFaceRegion { asset_id, region } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let fc = a.face_regions.entry(region.id.clone()).or_default();
                match &region.provenance {
                    TagProvenance::Auto {
                        model,
                        model_version,
                        confidence,
                    } => {
                        set_reg(&mut a.active, true, ts.clone());
                        let prop = AutoRegionProposal {
                            rect: region.rect,
                            kind: region.kind.clone(),
                            subject: region.subject.clone(),
                            display_name: region.display_name.clone(),
                            model: model.clone(),
                            model_version: model_version.clone(),
                            confidence: *confidence,
                            detector_landmarks: region.detector_landmarks,
                        };
                        set_reg(&mut fc.auto_reg, prop, ts);
                    }
                    TagProvenance::Human { actor_id } => {
                        set_reg(&mut a.active, true, ts.clone());
                        let st = HumanRegionState::Assigned {
                            rect: Some(region.rect),
                            kind: Some(region.kind.clone()),
                            subject: region.subject.clone(),
                            display_name: region.display_name.clone(),
                            actor_id: actor_id.clone(),
                            detector_landmarks: region.detector_landmarks,
                        };
                        set_reg(&mut fc.human_reg, st, ts.clone());
                        if let RegionSubject::Named(ref pid) = region.subject {
                            set_map_reg(
                                &mut fc.person_decisions,
                                pid.clone(),
                                PersonDecision::Approved,
                                ts,
                            );
                        }
                    }
                    TagProvenance::Rejected { actor_id, reason } => {
                        let r = reason.clone().unwrap_or(RejectReason::NotAFace);
                        match r {
                            RejectReason::WrongPerson(ref p_str) => {
                                if let Ok(pid) = PersonId::parse(p_str) {
                                    let dec = PersonDecision::Rejected {
                                        actor_id: actor_id.clone(),
                                        reason: r,
                                    };
                                    set_map_reg(&mut fc.person_decisions, pid, dec, ts);
                                }
                            }
                            other => {
                                let st = HumanRegionState::Rejected {
                                    rect: Some(region.rect),
                                    kind: Some(region.kind.clone()),
                                    actor_id: actor_id.clone(),
                                    reason: other,
                                };
                                set_reg(&mut fc.human_reg, st, ts);
                            }
                        }
                    }
                }
            }
            CatalogOp::AssignRegionPerson {
                asset_id,
                region_id,
                person_id,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                set_reg(&mut a.active, true, ts.clone());
                let fc = a.face_regions.entry(region_id.clone()).or_default();
                let st = HumanRegionState::Assigned {
                    rect: None,
                    kind: None,
                    subject: RegionSubject::Named(person_id.clone()),
                    display_name: None,
                    actor_id: ts.actor_id.clone(),
                    detector_landmarks: None,
                };
                set_reg(&mut fc.human_reg, st, ts.clone());
                set_map_reg(
                    &mut fc.person_decisions,
                    person_id.clone(),
                    PersonDecision::Approved,
                    ts,
                );
            }
            CatalogOp::RejectRegion {
                asset_id,
                region_id,
                reason,
            } => {
                let target_id = self.resolve_alias_id(*asset_id);
                let a = self.assets.entry(AssetKey(target_id)).or_default();
                let fc = a.face_regions.entry(region_id.clone()).or_default();
                match reason {
                    RejectReason::WrongPerson(p_str) => {
                        if let Ok(pid) = PersonId::parse(p_str) {
                            let dec = PersonDecision::Rejected {
                                actor_id: ts.actor_id.clone(),
                                reason: reason.clone(),
                            };
                            set_map_reg(&mut fc.person_decisions, pid, dec, ts);
                        }
                    }
                    _ => {
                        let st = HumanRegionState::Rejected {
                            rect: None,
                            kind: None,
                            actor_id: ts.actor_id.clone(),
                            reason: reason.clone(),
                        };
                        set_reg(&mut fc.human_reg, st, ts);
                    }
                }
            }
            CatalogOp::UpsertPerson {
                person_id,
                display_name,
                cover_region,
                hidden,
            } => {
                let norm_cr = cover_region.as_ref().map(|cr| {
                    cr.as_ref()
                        .map(|(aid, rid)| (self.resolve_alias_id(*aid), rid.clone()))
                });
                let p = self.people.entry(person_id.clone()).or_default();
                set_reg(&mut p.active, true, ts.clone());
                if let Some(dn) = display_name {
                    set_reg(&mut p.display_name, dn.clone(), ts.clone());
                }
                if let Some(nc) = norm_cr {
                    set_reg(&mut p.cover_region, nc, ts.clone());
                }
                if let Some(h) = hidden {
                    set_reg(&mut p.hidden, *h, ts);
                }
            }
            CatalogOp::NameCluster {
                cluster_id,
                person_id,
                display_name,
                region_refs,
            } => {
                let p = self.people.entry(person_id.clone()).or_default();
                set_reg(&mut p.active, true, ts.clone());
                set_reg(&mut p.display_name, display_name.clone(), ts.clone());
                set_map_reg(
                    &mut self.cluster_bindings,
                    cluster_id.clone(),
                    Some(person_id.clone()),
                    ts.clone(),
                );
                for (aid, rid) in region_refs {
                    let target_id = self.resolve_alias_id(*aid);
                    let a = self.assets.entry(AssetKey(target_id)).or_default();
                    set_reg(&mut a.active, true, ts.clone());
                    let fc = a.face_regions.entry(rid.clone()).or_default();
                    let st = HumanRegionState::Assigned {
                        rect: None,
                        kind: None,
                        subject: RegionSubject::Named(person_id.clone()),
                        display_name: Some(display_name.clone()),
                        actor_id: ts.actor_id.clone(),
                        detector_landmarks: None,
                    };
                    set_reg(&mut fc.human_reg, st, ts.clone());
                    set_map_reg(
                        &mut fc.person_decisions,
                        person_id.clone(),
                        PersonDecision::Approved,
                        ts.clone(),
                    );
                }
            }
            CatalogOp::MergePersons {
                source_id,
                target_id,
            } => {
                if source_id != target_id {
                    let src = self.people.entry(source_id.clone()).or_default();
                    set_reg(&mut src.alias_of, Some(target_id.clone()), ts.clone());
                    let dst = self.people.entry(target_id.clone()).or_default();
                    set_reg(&mut dst.active, true, ts);
                }
            }
            CatalogOp::SplitFacesToPerson {
                splits,
                new_person_id,
                display_name,
            } => {
                let p = self.people.entry(new_person_id.clone()).or_default();
                set_reg(&mut p.active, true, ts.clone());
                set_reg(&mut p.display_name, display_name.clone(), ts.clone());
                for split in splits {
                    let target_id = self.resolve_alias_id(split.asset_id);
                    let a = self.assets.entry(AssetKey(target_id)).or_default();
                    set_reg(&mut a.active, true, ts.clone());
                    let fc = a.face_regions.entry(split.region_id.clone()).or_default();
                    if let Some(ref old_pid) = split.from_person_id {
                        let dec = PersonDecision::Rejected {
                            actor_id: ts.actor_id.clone(),
                            reason: RejectReason::WrongPerson(old_pid.as_str().to_owned()),
                        };
                        set_map_reg(&mut fc.person_decisions, old_pid.clone(), dec, ts.clone());
                    }
                    let st = HumanRegionState::Assigned {
                        rect: None,
                        kind: None,
                        subject: RegionSubject::Named(new_person_id.clone()),
                        display_name: Some(display_name.clone()),
                        actor_id: ts.actor_id.clone(),
                        detector_landmarks: None,
                    };
                    set_reg(&mut fc.human_reg, st, ts.clone());
                    set_map_reg(
                        &mut fc.person_decisions,
                        new_person_id.clone(),
                        PersonDecision::Approved,
                        ts.clone(),
                    );
                }
            }
            CatalogOp::DismissCluster { cluster_id, hidden } => {
                set_map_reg(&mut self.cluster_hidden, cluster_id.clone(), *hidden, ts);
            }
            CatalogOp::RecordPublish { record } => {
                let mut rec = record.clone();
                rec.asset_id = self.resolve_alias_id(rec.asset_id);
                let key = PublishKey {
                    target_id: rec.target_id.clone(),
                    scope_id: rec.scope_id.clone(),
                    asset_id: rec.asset_id,
                    variant_id: rec.variant_id.clone(),
                };
                let inc = LwwRegister::new(rec.clone(), ts.clone());
                match self.publish_records.get_mut(&key) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        self.publish_records.insert(key, inc);
                    }
                }
                if let Ok(tk) = PublishRecord::kv_tag_key(
                    &rec.target_id,
                    rec.scope_id.as_deref(),
                    &rec.variant_id,
                ) {
                    let a = self.assets.entry(AssetKey(rec.asset_id)).or_default();
                    set_reg(&mut a.active, true, ts.clone());
                    let tc = a.typed_tags.entry(tk).or_default();
                    let status_val = match rec.status {
                        PublishStatus::Published => "published",
                        PublishStatus::Retracted => "retracted",
                        PublishStatus::Failed => "failed",
                    };
                    set_reg(
                        &mut tc.human_reg,
                        HumanTagState::Active {
                            value: TagValue::Keyword {
                                value: status_val.to_owned(),
                            },
                            actor_id: ts.actor_id.clone(),
                        },
                        ts,
                    );
                }
            }
            CatalogOp::RetractPublish {
                target_id,
                scope_id,
                asset_id,
                variant_id,
                retracted_at_ms,
            } => {
                let target_asset = self.resolve_alias_id(*asset_id);
                let key = PublishKey {
                    target_id: target_id.clone(),
                    scope_id: scope_id.clone(),
                    asset_id: target_asset,
                    variant_id: variant_id.clone(),
                };
                set_map_reg(
                    &mut self.publish_retracts,
                    key,
                    *retracted_at_ms,
                    ts.clone(),
                );
                if let Ok(tk) =
                    PublishRecord::kv_tag_key(target_id, scope_id.as_deref(), variant_id)
                {
                    let a = self.assets.entry(AssetKey(target_asset)).or_default();
                    set_reg(&mut a.active, true, ts.clone());
                    let tc = a.typed_tags.entry(tk).or_default();
                    set_reg(
                        &mut tc.human_reg,
                        HumanTagState::Active {
                            value: TagValue::Keyword {
                                value: "retracted".to_owned(),
                            },
                            actor_id: ts.actor_id.clone(),
                        },
                        ts,
                    );
                }
            }
            CatalogOp::UpsertWorkspaceDoc {
                namespace,
                doc_id,
                schema_version,
                payload_json,
            } => {
                let key = WorkspaceDocKey {
                    namespace: namespace.clone(),
                    doc_id: doc_id.clone(),
                };
                self.workspace_docs.entry(key).or_default().apply_upsert(
                    *schema_version,
                    payload_json.clone(),
                    &ts,
                );
            }
            CatalogOp::RemoveWorkspaceDoc { namespace, doc_id } => {
                let key = WorkspaceDocKey {
                    namespace: namespace.clone(),
                    doc_id: doc_id.clone(),
                };
                self.workspace_docs
                    .entry(key)
                    .or_default()
                    .apply_remove(&ts);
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

    pub(crate) fn migrate_alias_in_place(
        &mut self,
        from_id: AssetId,
        to_id: AssetId,
        ts: &HlcTimestamp,
    ) {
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

        // Rewrite publish records pointing at `from_id` to `to_id`.
        let pub_keys: Vec<PublishKey> = self
            .publish_records
            .keys()
            .filter(|k| k.asset_id == from_id)
            .cloned()
            .collect();
        for old_pk in pub_keys {
            if let Some(mut reg) = self.publish_records.remove(&old_pk) {
                reg.value.asset_id = to_id;
                let new_pk = PublishKey {
                    asset_id: to_id,
                    ..old_pk
                };
                match self.publish_records.get_mut(&new_pk) {
                    Some(cur) => cur.merge(reg),
                    None => {
                        self.publish_records.insert(new_pk, reg);
                    }
                }
            }
        }
        let ret_keys: Vec<PublishKey> = self
            .publish_retracts
            .keys()
            .filter(|k| k.asset_id == from_id)
            .cloned()
            .collect();
        for old_pk in ret_keys {
            if let Some(reg) = self.publish_retracts.remove(&old_pk) {
                let new_pk = PublishKey {
                    asset_id: to_id,
                    ..old_pk
                };
                match self.publish_retracts.get_mut(&new_pk) {
                    Some(cur) => cur.merge(reg),
                    None => {
                        self.publish_retracts.insert(new_pk, reg);
                    }
                }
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

        for (from_key, other_alias) in &other.aliases {
            match self.aliases.get_mut(from_key) {
                Some(cur) => cur.merge(other_alias.clone()),
                None => {
                    self.aliases.insert(*from_key, other_alias.clone());
                }
            }
        }
        // Normalize existing aliases and coalesce `other.assets` by canonical ID BEFORE
        // watermark-filtered merge so compacted post-promotion and uncoalesced pre-promotion
        // states converge symmetrically without dropping live heads.
        self.normalize_aliases_after_merge();
        let self_covered_before = self.covered_watermarks.clone();
        let empty_asset = AssetCrdt::default();
        let mut other_by_canon: BTreeMap<AssetKey, std::borrow::Cow<'_, AssetCrdt>> =
            BTreeMap::new();
        for (id, other_asset) in &other.assets {
            let canon_key = AssetKey(self.resolve_alias_id(id.as_asset_id()));
            match other_by_canon.entry(canon_key) {
                std::collections::btree_map::Entry::Occupied(mut ent) => {
                    ent.get_mut().to_mut().merge(other_asset);
                }
                std::collections::btree_map::Entry::Vacant(ent) => {
                    ent.insert(std::borrow::Cow::Borrowed(other_asset));
                }
            }
        }

        for (canon_key, other_asset) in &other_by_canon {
            match self.assets.get_mut(canon_key) {
                Some(cur) => cur.merge_with_watermarks(
                    other_asset.as_ref(),
                    &self_covered_before,
                    &other.covered_watermarks,
                ),
                None => {
                    let mut merged = AssetCrdt::default();
                    merged.merge_with_watermarks(
                        other_asset.as_ref(),
                        &self_covered_before,
                        &other.covered_watermarks,
                    );
                    self.assets.insert(*canon_key, merged);
                }
            }
        }
        if !other.covered_watermarks.is_empty() {
            for (key, cur) in &mut self.assets {
                if !other_by_canon.contains_key(key) {
                    cur.merge_with_watermarks(
                        &empty_asset,
                        &self_covered_before,
                        &other.covered_watermarks,
                    );
                }
            }
        }
        for (lid, other_loc) in &other.locations {
            match self.locations.get_mut(lid) {
                Some(cur) => cur.merge(other_loc),
                None => {
                    self.locations.insert(lid.clone(), other_loc.clone());
                }
            }
        }
        for (wk, other_doc) in &other.workspace_docs {
            match self.workspace_docs.get_mut(wk) {
                Some(cur) => cur.merge(other_doc),
                None => {
                    self.workspace_docs.insert(wk.clone(), other_doc.clone());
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
        for (pid, other_person) in &other.people {
            match self.people.get_mut(pid) {
                Some(cur) => cur.merge(other_person),
                None => {
                    self.people.insert(pid.clone(), other_person.clone());
                }
            }
        }
        for (cid, reg) in &other.cluster_bindings {
            match self.cluster_bindings.get_mut(cid) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.cluster_bindings.insert(cid.clone(), reg.clone());
                }
            }
        }
        for (cid, reg) in &other.cluster_hidden {
            match self.cluster_hidden.get_mut(cid) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.cluster_hidden.insert(cid.clone(), reg.clone());
                }
            }
        }
        for (bid, reg) in &other.batches {
            match self.batches.get_mut(bid) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.batches.insert(bid.clone(), reg.clone());
                }
            }
        }
        for (pk, reg) in &other.publish_records {
            match self.publish_records.get_mut(pk) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.publish_records.insert(pk.clone(), reg.clone());
                }
            }
        }
        for (pk, reg) in &other.publish_retracts {
            match self.publish_retracts.get_mut(pk) {
                Some(cur) => cur.merge(reg.clone()),
                None => {
                    self.publish_retracts.insert(pk.clone(), reg.clone());
                }
            }
        }
        for (bid, ts) in &other.batch_max_ts {
            match self.batch_max_ts.get_mut(bid) {
                Some(cur) if ts > cur => *cur = ts.clone(),
                Some(_) => {}
                None => {
                    self.batch_max_ts.insert(bid.clone(), ts.clone());
                }
            }
        }
        for (actor, ts) in &other.actor_watermarks {
            self.record_watermark(ts);
            let _ = actor;
        }
        for (actor, ts) in &other.covered_watermarks {
            match self.covered_watermarks.get_mut(actor) {
                Some(cur) if ts > cur => *cur = ts.clone(),
                Some(_) => {}
                None => {
                    self.covered_watermarks.insert(actor.clone(), ts.clone());
                }
            }
        }
        self.normalize_aliases_after_merge();
    }

    /// Marks `covered` as compacted checkpoint watermarks and prunes covered `superseded` variant
    /// revision history (safe because `merge_with_watermarks` uses `covered_watermarks` to prevent
    /// resurrection of pruned heads).
    pub fn compact_covered_watermarks(&mut self, covered: &BTreeMap<ActorId, HlcTimestamp>) {
        for (actor, ts) in covered {
            match self.covered_watermarks.get_mut(actor) {
                Some(cur) if ts > cur => *cur = ts.clone(),
                Some(_) => {}
                None => {
                    self.covered_watermarks.insert(actor.clone(), ts.clone());
                }
            }
        }
        for ac in self.assets.values_mut() {
            for vc in ac.variants.values_mut() {
                vc.recipe.prune_covered_superseded(&self.covered_watermarks);
            }
        }
    }

    /// Pure functional merge returning a new combined [`CatalogState`].
    pub fn merged(&self, other: &Self) -> Self {
        let mut out = self.clone();
        out.merge(other);
        out
    }

    /// Resolves any `MergePersons` redirect chain (`source_id -> ... -> canonical_id`),
    /// breaking concurrent cycles deterministically by lowest canonical [`PersonId`].
    pub fn resolve_person_id(&self, id: &PersonId) -> PersonId {
        let mut cur = id.clone();
        let mut visited: Vec<PersonId> = Vec::new();
        let max_steps = self.people.len().saturating_add(1).max(16);
        for _ in 0..max_steps {
            let Some(p) = self.people.get(&cur) else {
                break;
            };
            let Some(next) = p.alias_of.as_ref().and_then(|r| r.value.clone()) else {
                break;
            };
            if let Some(pos) = visited.iter().position(|seen| seen == &cur) {
                return visited[pos..].iter().min().cloned().unwrap_or(cur);
            }
            visited.push(cur);
            cur = next;
        }
        cur
    }

    /// Resolves a single active [`PersonRecord`] by ID (following `alias_of` redirects).
    pub fn get_person(&self, id: &PersonId) -> Option<PersonRecord> {
        let canon = self.resolve_person_id(id);
        let mut rec = self.people.get(&canon)?.resolve(canon.clone())?;
        rec.alias_of = None;
        Some(rec)
    }

    /// Resolves all active (non-aliased) [`PersonRecord`]s ordered by `(display_name, id)`.
    pub fn active_people(&self) -> Vec<PersonRecord> {
        let mut out: Vec<PersonRecord> = self
            .people
            .iter()
            .filter_map(|(pid, pc)| {
                if self.resolve_person_id(pid) != *pid {
                    return None;
                }
                pc.resolve(pid.clone())
            })
            .collect();
        out.sort_by(|a, b| {
            a.display_name
                .to_lowercase()
                .cmp(&b.display_name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// Returns whether `cluster_id` has been explicitly dismissed/hidden.
    pub fn is_cluster_hidden(&self, cluster_id: &ClusterId) -> bool {
        self.cluster_hidden.get(cluster_id).is_some_and(|r| r.value)
    }

    /// Looks up recorded batch metadata by [`BatchId`].
    pub fn get_batch(&self, batch_id: &BatchId) -> Option<&BatchMeta> {
        self.batches.get(batch_id).map(|r| &r.value)
    }

    /// Lists all recorded [`BatchMeta`] entries ordered newest-first.
    pub fn list_batches(&self) -> Vec<&BatchMeta> {
        let mut list: Vec<&BatchMeta> = self.batches.values().map(|r| &r.value).collect();
        list.sort_by(|a, b| {
            b.created_wall_ms
                .cmp(&a.created_wall_ms)
                .then_with(|| b.batch_id.cmp(&a.batch_id))
        });
        list
    }

    fn resolve_publish_entry(
        &self,
        key: &PublishKey,
        rec_reg: Option<&LwwRegister<PublishRecord>>,
        ret_reg: Option<&LwwRegister<i64>>,
    ) -> Option<PublishRecord> {
        match (rec_reg, ret_reg) {
            (Some(rec), Some(ret)) if ret.ts > rec.ts => {
                let mut out = rec.value.clone();
                out.status = PublishStatus::Retracted;
                out.published_at_ms = ret.value;
                Some(out)
            }
            (Some(rec), _) => Some(rec.value.clone()),
            (None, Some(ret)) => Some(PublishRecord {
                target_id: key.target_id.clone(),
                scope_id: key.scope_id.clone(),
                asset_id: key.asset_id,
                variant_id: key.variant_id.clone(),
                publish_fingerprint: [0u8; 32],
                source_tier: PublishSourceTier::FullOriginal,
                remote_item_id: None,
                remote_url: None,
                published_at_ms: ret.value,
                status: PublishStatus::Retracted,
            }),
            (None, None) => None,
        }
    }

    /// Returns a specific [`PublishRecord`] if recorded.
    pub fn get_publish_record(
        &self,
        target_id: &str,
        scope_id: Option<&str>,
        asset_id: AssetId,
        variant_id: &VariantId,
    ) -> Option<PublishRecord> {
        let canon = self.resolve_alias_id(asset_id);
        let key = PublishKey {
            target_id: target_id.to_owned(),
            scope_id: scope_id.map(ToOwned::to_owned),
            asset_id: canon,
            variant_id: variant_id.clone(),
        };
        self.resolve_publish_entry(
            &key,
            self.publish_records.get(&key),
            self.publish_retracts.get(&key),
        )
    }

    /// Lists all [`PublishRecord`] entries matching `(target_id, scope_id)`.
    pub fn publish_records_for_target(
        &self,
        target_id: &str,
        scope_id: Option<&str>,
    ) -> Vec<PublishRecord> {
        let mut keys: std::collections::BTreeSet<&PublishKey> = self
            .publish_records
            .keys()
            .filter(|k| k.target_id == target_id && k.scope_id.as_deref() == scope_id)
            .collect();
        keys.extend(
            self.publish_retracts
                .keys()
                .filter(|k| k.target_id == target_id && k.scope_id.as_deref() == scope_id),
        );
        keys.into_iter()
            .filter_map(|k| {
                self.resolve_publish_entry(
                    k,
                    self.publish_records.get(k),
                    self.publish_retracts.get(k),
                )
            })
            .collect()
    }

    fn enrich_resolved_asset(&self, asset: Asset) -> Asset {
        let aid = asset.id;
        self.enrich_resolved_asset_with_crdt(asset, self.assets.get(&AssetKey(aid)))
    }

    pub(crate) fn enrich_resolved_asset_with_crdt(
        &self,
        mut asset: Asset,
        asset_crdt: Option<&AssetCrdt>,
    ) -> Asset {
        for reg in &mut asset.metadata.face_regions {
            let fc_opt = asset_crdt.and_then(|ac| ac.face_regions.get(&reg.id));
            if matches!(reg.provenance, TagProvenance::Human { .. })
                && let RegionSubject::Named(ref pid) = reg.subject
            {
                let canon = self.resolve_person_id(pid);
                let human_ts = fc_opt.and_then(|fc| fc.human_reg.as_ref().map(|h| &h.ts));
                if fc_opt.is_some_and(|fc| fc.is_person_rejected_canonical(self, &canon, human_ts))
                {
                    if let Some(auto_reg) = fc_opt.and_then(|fc| fc.resolve_auto_only(&reg.id)) {
                        *reg = auto_reg;
                    } else {
                        reg.subject = RegionSubject::Unassigned;
                        reg.display_name = None;
                    }
                }
            }

            let is_auto = matches!(reg.provenance, TagProvenance::Auto { .. });
            match &reg.subject {
                RegionSubject::Named(pid) => {
                    let canon = self.resolve_person_id(pid);
                    if is_auto
                        && fc_opt
                            .is_some_and(|fc| fc.is_person_rejected_canonical(self, &canon, None))
                    {
                        reg.subject = RegionSubject::Unassigned;
                        reg.display_name = None;
                    } else {
                        reg.display_name = self
                            .get_person(&canon)
                            .map(|p| p.display_name)
                            .or_else(|| reg.display_name.clone());
                        reg.subject = RegionSubject::Named(canon);
                    }
                }
                RegionSubject::Cluster(cid) => {
                    if let Some(binding) = self.cluster_bindings.get(cid)
                        && let Some(ref pid) = binding.value
                    {
                        let canon = self.resolve_person_id(pid);
                        if fc_opt
                            .is_some_and(|fc| fc.is_person_rejected_canonical(self, &canon, None))
                        {
                            reg.subject = RegionSubject::Unassigned;
                            reg.display_name = None;
                        } else {
                            reg.display_name = self
                                .get_person(&canon)
                                .map(|p| p.display_name)
                                .or_else(|| reg.display_name.clone());
                            reg.subject = RegionSubject::Named(canon);
                        }
                    }
                }
                RegionSubject::Unassigned => {}
            }
        }
        // Project synced non-dead replicas with known canonical_uri into `asset.locations`
        // when no legacy LocationBinding already covers the same `(endpoint_uri, rel_path)`.
        for rep in &asset.replicas {
            if !rep.state.presence.is_alive() {
                continue;
            }
            let Some(def) = self.get_location_def(&rep.location_id) else {
                continue;
            };
            if !def.is_non_dead() {
                continue;
            }
            let Some(ref raw_uri) = def.canonical_uri else {
                continue;
            };
            let Ok(ep) = EndpointUri::parse(raw_uri) else {
                continue;
            };
            let already = asset
                .locations
                .iter()
                .any(|l| l.endpoint_uri == ep && l.rel_path == rep.rel_path);
            if !already {
                asset.locations.push(LocationBinding {
                    endpoint_uri: ep,
                    rel_path: rep.rel_path.clone(),
                    role: rep.state.role,
                    present: rep.state.presence.is_available(),
                    byte_len: rep.state.byte_len,
                    mtime_ns: rep.state.mtime_ns,
                    sidecar_path: rep.state.sidecar_path.clone(),
                    sidecar_blake3: rep.state.sidecar_blake3,
                });
            }
        }
        asset
    }

    /// Resolves a single synced [`LocationDef`] by [`LocationId`].
    pub fn get_location_def(&self, id: &LocationId) -> Option<LocationDef> {
        self.locations.get(id)?.resolve(id.clone())
    }

    /// Resolves all active synced [`LocationDef`]s keyed by [`LocationId`].
    pub fn active_location_defs(&self) -> BTreeMap<LocationId, LocationDef> {
        self.locations
            .iter()
            .filter_map(|(id, crdt)| crdt.resolve(id.clone()).map(|def| (id.clone(), def)))
            .collect()
    }

    /// Resolves a single active [`WorkspaceDoc`] and its LWW timestamp in UTC unix ms.
    pub fn get_workspace_doc(&self, namespace: &str, doc_id: &str) -> Option<(WorkspaceDoc, i64)> {
        let key = WorkspaceDocKey {
            namespace: namespace.to_owned(),
            doc_id: doc_id.to_owned(),
        };
        self.workspace_docs.get(&key)?.resolve(&key)
    }

    /// Resolves all active [`WorkspaceDoc`]s (optionally filtered by `namespace`) with their LWW timestamps.
    pub fn active_workspace_docs(&self, namespace: Option<&str>) -> Vec<(WorkspaceDoc, i64)> {
        self.workspace_docs
            .iter()
            .filter(|(k, _)| namespace.is_none_or(|ns| k.namespace == ns))
            .filter_map(|(k, crdt)| crdt.resolve(k))
            .collect()
    }

    /// Returns the winning head timestamp for `(asset_id, variant_id)`, if present.
    pub fn winning_variant_head(
        &self,
        asset_id: AssetId,
        variant_id: &VariantId,
    ) -> Option<HlcTimestamp> {
        let canon = self.resolve_alias_id(asset_id);
        self.assets
            .get(&AssetKey(canon))?
            .variants
            .get(variant_id)?
            .winning_head_ts()
    }

    /// Returns `base_revs` for an ordinary sequential edit on `(asset_id, variant_id)`
    /// (winning head + any identical-recipe duplicate heads; never supersedes distinct conflict heads).
    pub fn winning_variant_base_revs(
        &self,
        asset_id: AssetId,
        variant_id: &VariantId,
    ) -> Vec<HlcTimestamp> {
        let canon = self.resolve_alias_id(asset_id);
        self.assets
            .get(&AssetKey(canon))
            .and_then(|ac| ac.variants.get(variant_id))
            .map_or_else(Vec::new, VariantCrdt::winning_base_revs)
    }

    /// Returns all active [`VariantConflict`] entries across all active assets.
    pub fn variant_conflicts(&self) -> Vec<VariantConflict> {
        let mut out = Vec::new();
        for (key, ac) in &self.assets {
            if let Some(asset) = ac.resolve(key.as_asset_id()) {
                out.extend(asset.variant_conflicts);
            }
        }
        out
    }

    /// Emits CRDT events resolving a concurrent [`VariantConflict`] using `KeepA`, `KeepB`, or `KeepBoth`.
    pub fn resolve_variant_conflict_events(
        &self,
        target_variant: &VariantRef,
        conflict_rev: Option<&HlcTimestamp>,
        choice: ConflictResolutionChoice,
        copy_name: Option<String>,
        clock: &mut HlcClock,
        now_ms: i64,
    ) -> Result<Vec<CatalogEvent>> {
        let canon = self.resolve_alias_id(target_variant.asset_id);
        let variant_id = &target_variant.variant_id;
        let asset = self
            .get_asset(canon)
            .ok_or_else(|| CatalogError::NotFound(format!("asset '{canon}'")))?;
        let conflicts: Vec<&VariantConflict> = asset
            .variant_conflicts
            .iter()
            .filter(|c| &c.variant_id == variant_id)
            .collect();
        let target = match conflict_rev {
            Some(rev) => conflicts
                .into_iter()
                .find(|c| &c.conflict_rev == rev)
                .ok_or_else(|| {
                    CatalogError::NotFound(format!(
                        "variant conflict ({canon}, {variant_id}, {rev:?})"
                    ))
                })?,
            None => conflicts.into_iter().next().ok_or_else(|| {
                CatalogError::NotFound(format!(
                    "no pending variant conflict for ({canon}, {variant_id})"
                ))
            })?,
        };
        let vc = self
            .assets
            .get(&AssetKey(canon))
            .and_then(|ac| ac.variants.get(variant_id))
            .ok_or_else(|| CatalogError::NotFound(format!("variant ({canon}, {variant_id})")))?;
        let mut base_revs: Vec<HlcTimestamp> = vc
            .recipe
            .heads
            .iter()
            .filter(|(ts, r)| {
                if *ts == &target.winning_rev || *ts == &target.conflict_rev {
                    return true;
                }
                let eff = vc.effective_recipe_for_head(ts, r);
                eff == target.winning_recipe || eff == target.conflict_recipe
            })
            .map(|(ts, _)| ts.clone())
            .collect();
        base_revs.sort();
        base_revs.dedup();

        let existing_primary = asset.variants.get(variant_id);
        let primary_name = existing_primary.and_then(|v| v.name.clone());
        let primary_is_master = existing_primary.map_or(variant_id.is_master(), |v| v.is_master);

        let mut events = Vec::new();
        match choice {
            ConflictResolutionChoice::KeepA => {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertVariant {
                        asset_id: canon,
                        variant: Variant::from_recipe(
                            variant_id.clone(),
                            primary_name,
                            primary_is_master,
                            target.winning_recipe.clone(),
                        ),
                        base_revs,
                    },
                )?);
            }
            ConflictResolutionChoice::KeepB => {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertVariant {
                        asset_id: canon,
                        variant: Variant::from_recipe(
                            variant_id.clone(),
                            primary_name,
                            primary_is_master,
                            target.conflict_recipe.clone(),
                        ),
                        base_revs,
                    },
                )?);
            }
            ConflictResolutionChoice::KeepBoth => {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertVariant {
                        asset_id: canon,
                        variant: Variant::from_recipe(
                            variant_id.clone(),
                            primary_name,
                            primary_is_master,
                            target.winning_recipe.clone(),
                        ),
                        base_revs,
                    },
                )?);
                let label = copy_name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("From {}", target.conflict_rev.actor_id));
                let copy_base_revs =
                    self.winning_variant_base_revs(canon, &target.conflict_variant_id);
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertVariant {
                        asset_id: canon,
                        variant: Variant::from_recipe(
                            target.conflict_variant_id.clone(),
                            Some(label),
                            false,
                            target.conflict_recipe.clone(),
                        ),
                        base_revs: copy_base_revs,
                    },
                )?);
            }
        }
        Ok(events)
    }

    /// Computes how many distinct non-dead `location_id`s hold an available original-tier copy
    /// and whether `required_copies` is satisfied.
    pub fn backup_satisfied_for_asset(&self, asset_id: AssetId, required_copies: u32) -> bool {
        let Some(asset) = self.get_asset(asset_id) else {
            return false;
        };
        let defs = self.active_location_defs();
        asset.satisfies_min_copies(&defs, required_copies)
    }

    /// Resolves a single active [`Asset`] by [`AssetId`], following any promotion aliases.
    pub fn get_asset(&self, id: AssetId) -> Option<Asset> {
        let canon = self.resolve_alias_id(id);
        let asset = self.assets.get(&AssetKey(canon))?.resolve(canon)?;
        Some(self.enrich_resolved_asset(asset))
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
            .filter_map(|(k, a)| {
                a.resolve(k.as_asset_id())
                    .map(|asset| self.enrich_resolved_asset(asset))
            })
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

    /// Finds an active asset bound to `(endpoint_uri, rel_path)` (checking legacy locations and active replicas).
    pub fn find_by_location(
        &self,
        endpoint_uri: &EndpointUri,
        rel_path: &RelPath,
    ) -> Option<Asset> {
        let key = LocationKey {
            endpoint_uri: endpoint_uri.clone(),
            rel_path: rel_path.clone(),
        };
        let matching_loc_ids: BTreeSet<LocationId> = self
            .active_location_defs()
            .into_iter()
            .filter_map(|(id, def)| {
                def.canonical_uri
                    .as_deref()
                    .and_then(|u| EndpointUri::parse(u).ok())
                    .filter(|ep| ep == endpoint_uri)
                    .map(|_| id)
            })
            .collect();
        self.assets.iter().find_map(|(aid, ac)| {
            let legacy_hit = ac.locations.get(&key).is_some_and(|r| r.value.is_some());
            let replica_hit = !matching_loc_ids.is_empty()
                && matching_loc_ids.iter().any(|lid| {
                    let rk = ReplicaKey {
                        location_id: lid.clone(),
                        rel_path: rel_path.clone(),
                    };
                    ac.replicas
                        .get(&rk)
                        .is_some_and(|r| r.value.presence.is_alive())
                });
            if legacy_hit || replica_hit {
                ac.resolve(aid.as_asset_id())
                    .map(|a| self.enrich_resolved_asset(a))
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
        for def in self.active_location_defs().into_values() {
            events.push(CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertLocationDef { def },
            )?);
        }
        for (doc, _) in self.active_workspace_docs(None) {
            events.push(CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertWorkspaceDoc {
                    namespace: doc.namespace,
                    doc_id: doc.doc_id,
                    schema_version: doc.schema_version,
                    payload_json: doc.payload_json,
                },
            )?);
        }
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
            for rep in &asset.replicas {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertReplica {
                        asset_id: asset.id,
                        key: ReplicaKey {
                            location_id: rep.location_id.clone(),
                            rel_path: rep.rel_path.clone(),
                        },
                        replica: rep.state.clone(),
                    },
                )?);
            }
            for binding in &asset.locations {
                let already_from_replica = asset.replicas.iter().any(|r| {
                    r.rel_path == binding.rel_path
                        && self
                            .get_location_def(&r.location_id)
                            .and_then(|d| d.canonical_uri)
                            .is_some_and(|u| u == binding.endpoint_uri.as_str())
                });
                if !already_from_replica {
                    events.push(CatalogEvent::new(
                        clock.tick(now_ms),
                        CatalogOp::UpsertLocation {
                            asset_id: asset.id,
                            binding: binding.clone(),
                        },
                    )?);
                }
            }
            // Seed only resolved primary variants; ephemeral unresolved conflict projections are
            // derived from multi-head MVRs rather than materialized as standalone VariantCrdts.
            let conflict_vids: BTreeSet<&VariantId> = asset
                .variant_conflicts
                .iter()
                .map(|c| &c.conflict_variant_id)
                .collect();
            for variant in asset.variants.values() {
                if conflict_vids.contains(&variant.id) {
                    continue;
                }
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertVariant {
                        asset_id: asset.id,
                        variant: variant.clone(),
                        base_revs: Vec::new(),
                    },
                )?);
            }
            for region in &asset.metadata.face_regions {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertFaceRegion {
                        asset_id: asset.id,
                        region: region.clone(),
                    },
                )?);
            }
        }
        for person in self.active_people() {
            events.push(CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertPerson {
                    person_id: person.id,
                    display_name: Some(person.display_name),
                    cover_region: Some(person.cover_region),
                    hidden: Some(person.hidden),
                },
            )?);
        }
        for (cid, reg) in &self.cluster_hidden {
            if reg.value {
                events.push(CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::DismissCluster {
                        cluster_id: cid.clone(),
                        hidden: true,
                    },
                )?);
            }
        }
        for reg in self.batches.values() {
            events.push(CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::RecordBatchMeta {
                    meta: reg.value.clone(),
                },
            )?);
        }
        let mut pub_keys: std::collections::BTreeSet<&PublishKey> =
            self.publish_records.keys().collect();
        pub_keys.extend(self.publish_retracts.keys());
        for pk in pub_keys {
            if let Some(rec) = self.resolve_publish_entry(
                pk,
                self.publish_records.get(pk),
                self.publish_retracts.get(pk),
            ) {
                if rec.status == PublishStatus::Retracted {
                    if self.publish_records.contains_key(pk) {
                        events.push(CatalogEvent::new(
                            clock.tick(now_ms),
                            CatalogOp::RecordPublish {
                                record: self.publish_records[pk].value.clone(),
                            },
                        )?);
                    }
                    events.push(CatalogEvent::new(
                        clock.tick(now_ms),
                        CatalogOp::RetractPublish {
                            target_id: rec.target_id,
                            scope_id: rec.scope_id,
                            asset_id: rec.asset_id,
                            variant_id: rec.variant_id,
                            retracted_at_ms: rec.published_at_ms,
                        },
                    )?);
                } else {
                    events.push(CatalogEvent::new(
                        clock.tick(now_ms),
                        CatalogOp::RecordPublish { record: rec },
                    )?);
                }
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

    /// Builds a hierarchical tree of all active keyword tags (`A|B|C`) with deduplicated
    /// subtree asset rollup counts and pending `Auto`-provenance assertion counts.
    pub fn tag_tree_rollups(&self) -> Vec<TagTreeNode> {
        let mut direct_assets: BTreeMap<TagPath, BTreeSet<AssetKey>> = BTreeMap::new();
        let mut subtree_assets: BTreeMap<TagPath, BTreeSet<AssetKey>> = BTreeMap::new();
        let mut auto_pending: BTreeMap<TagPath, usize> = BTreeMap::new();
        let mut all_paths: BTreeSet<TagPath> = BTreeSet::new();

        for asset in self.active_assets() {
            let mut asset_tags: BTreeSet<TagPath> = asset.metadata.tags.clone();
            for entry in asset.metadata.typed_tags.values() {
                if entry.key.namespace() == "kw"
                    && let Ok(tp) = TagPath::parse(entry.key.name())
                {
                    if matches!(entry.provenance, TagProvenance::Auto { .. }) {
                        *auto_pending.entry(tp.clone()).or_insert(0) += 1;
                    }
                    asset_tags.insert(tp);
                }
            }
            for tp in &asset_tags {
                direct_assets
                    .entry(tp.clone())
                    .or_default()
                    .insert(AssetKey(asset.id));
                for anc in tp.ancestors() {
                    all_paths.insert(anc.clone());
                    subtree_assets
                        .entry(anc)
                        .or_default()
                        .insert(AssetKey(asset.id));
                }
                all_paths.insert(tp.clone());
                subtree_assets
                    .entry(tp.clone())
                    .or_default()
                    .insert(AssetKey(asset.id));
            }
        }

        fn build_children(
            parent: Option<&TagPath>,
            all_paths: &BTreeSet<TagPath>,
            direct_assets: &BTreeMap<TagPath, BTreeSet<AssetKey>>,
            subtree_assets: &BTreeMap<TagPath, BTreeSet<AssetKey>>,
            auto_pending: &BTreeMap<TagPath, usize>,
        ) -> Vec<TagTreeNode> {
            let mut nodes = Vec::new();
            for path in all_paths {
                let p = path.parent();
                if p.as_ref() != parent {
                    continue;
                }
                let children = build_children(
                    Some(path),
                    all_paths,
                    direct_assets,
                    subtree_assets,
                    auto_pending,
                );
                let auto_subtree: usize = auto_pending
                    .iter()
                    .filter(|(k, _)| k.is_in_subtree(path))
                    .map(|(_, c)| *c)
                    .sum();
                nodes.push(TagTreeNode {
                    path: path.clone(),
                    label: path.leaf().to_owned(),
                    direct_count: direct_assets.get(path).map_or(0, BTreeSet::len),
                    subtree_count: subtree_assets.get(path).map_or(0, BTreeSet::len),
                    auto_pending_count: auto_subtree,
                    children,
                });
            }
            nodes
        }

        build_children(
            None,
            &all_paths,
            &direct_assets,
            &subtree_assets,
            &auto_pending,
        )
    }

    fn has_tag_in_subtree(&self, root: &TagPath) -> bool {
        self.active_assets().into_iter().any(|a| {
            a.metadata.tags.iter().any(|t| t.is_in_subtree(root))
                || a.metadata.typed_tags.keys().any(|k| {
                    k.namespace() == "kw"
                        && TagPath::parse(k.name()).is_ok_and(|tp| tp.is_in_subtree(root))
                })
        })
    }

    /// Renames `source` leaf segment to `new_leaf`, updating all descendants (`source|*`) and
    /// matching `Smart` collection predicates under a single atomic [`BatchId`].
    pub fn rename_tag(
        &mut self,
        clock: &mut HlcClock,
        now_ms: i64,
        source: &TagPath,
        new_leaf: &str,
        on_collision: TagCollisionPolicy,
    ) -> Result<Vec<CatalogEvent>> {
        let trimmed = new_leaf.trim();
        if trimmed.is_empty()
            || trimmed.contains('|')
            || trimmed.len() > 256
            || trimmed.chars().any(char::is_control)
        {
            return Err(CatalogError::invalid_field(
                "tag.leaf",
                "tag segment must be non-empty without '|' or control characters",
            ));
        }
        let target_raw = match source.parent() {
            Some(p) => TagPath::parse(&format!("{p}|{trimmed}"))?,
            None => TagPath::parse(trimmed)?,
        };
        if &target_raw == source {
            return Ok(Vec::new());
        }
        self.rewrite_tag_subtree(clock, now_ms, source, &target_raw, on_collision, "rename")
    }

    /// Re-parents `source` (+ all descendants `source|*`) under `new_parent` (`None` = root),
    /// strictly rejecting cycles (`CycleDetected`) and updating Smart Collection predicates.
    pub fn reparent_tag(
        &mut self,
        clock: &mut HlcClock,
        now_ms: i64,
        source: &TagPath,
        new_parent: Option<&TagPath>,
        on_collision: TagCollisionPolicy,
    ) -> Result<Vec<CatalogEvent>> {
        if let Some(np) = new_parent
            && (np == source || np.is_in_subtree(source))
        {
            return Err(CatalogError::CycleDetected {
                source_tag: source.to_string(),
                target_tag: np.to_string(),
            });
        }
        if source.parent().as_ref() == new_parent {
            return Ok(Vec::new());
        }
        let leaf = source.leaf();
        let target_raw = match new_parent {
            Some(np) => TagPath::parse(&format!("{np}|{leaf}"))?,
            None => TagPath::parse(leaf)?,
        };
        self.rewrite_tag_subtree(clock, now_ms, source, &target_raw, on_collision, "reparent")
    }

    /// Merges `source` (and optionally its subtree) into `target`, deduplicating assets and
    /// preserving `Human > Auto > Rejected` precedence.
    pub fn merge_tags(
        &mut self,
        clock: &mut HlcClock,
        now_ms: i64,
        source: &TagPath,
        target: &TagPath,
        include_subtree: bool,
    ) -> Result<Vec<CatalogEvent>> {
        if source == target {
            return Ok(Vec::new());
        }
        if include_subtree && target.is_in_subtree(source) {
            return Err(CatalogError::CycleDetected {
                source_tag: source.to_string(),
                target_tag: target.to_string(),
            });
        }
        if include_subtree {
            return self.rewrite_tag_subtree(
                clock,
                now_ms,
                source,
                target,
                TagCollisionPolicy::Merge,
                "merge",
            );
        }
        let first_ts = clock.tick(now_ms);
        let batch_id = BatchId::generate(
            &first_ts.actor_id,
            first_ts.wall_ms,
            first_ts.logical,
            "merge_tag",
        );
        let mut events = Vec::new();
        let assets = self.active_assets();
        for asset in &assets {
            if asset.metadata.tags.contains(source) {
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::RemoveTag {
                        asset_id: asset.id,
                        tag: source.clone(),
                    },
                )?);
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::AddTag {
                        asset_id: asset.id,
                        tag: target.clone(),
                    },
                )?);
            }
            if let Ok(src_key) = TagKey::new("kw", source.as_str())
                && let Some(entry) = asset.metadata.typed_tags.get(&src_key)
                && let Ok(dst_key) = TagKey::new("kw", target.as_str())
            {
                let dst_has_human = asset
                    .metadata
                    .typed_tags
                    .get(&dst_key)
                    .is_some_and(|e| matches!(e.provenance, TagProvenance::Human { .. }));
                let dst_rejected = asset.metadata.rejected_tags.contains_key(&dst_key);
                let src_is_auto = matches!(entry.provenance, TagProvenance::Auto { .. });
                if !(src_is_auto && (dst_has_human || dst_rejected)) {
                    events.push(CatalogEvent::with_batch(
                        clock.tick(now_ms),
                        batch_id.clone(),
                        CatalogOp::SetTypedTag {
                            asset_id: asset.id,
                            key: dst_key,
                            value: Some(TagValue::Keyword {
                                value: target.as_str().to_owned(),
                            }),
                            provenance: entry.provenance.clone(),
                        },
                    )?);
                }
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::EditTypedTagProvenance {
                        asset_id: asset.id,
                        key: src_key,
                        action: TypedTagProvenanceAction::Remove,
                    },
                )?);
            }
        }
        self.append_smart_collection_tag_updates(
            clock,
            now_ms,
            &batch_id,
            (source, target, false),
            &mut events,
        )?;
        self.apply_events(&events)?;
        Ok(events)
    }

    /// Deletes a tag node using [`DeleteTagMode::ReparentChildren`] or [`DeleteTagMode::DeleteSubtree`].
    ///
    /// Emits `RejectReason::DismissedAutoTag` tombstones for any `Auto`-provenance assertions removed.
    pub fn delete_tag(
        &mut self,
        clock: &mut HlcClock,
        now_ms: i64,
        target: &TagPath,
        mode: DeleteTagMode,
    ) -> Result<Vec<CatalogEvent>> {
        let first_ts = clock.tick(now_ms);
        let batch_id = BatchId::generate(
            &first_ts.actor_id,
            first_ts.wall_ms,
            first_ts.logical,
            "delete_tag",
        );
        let actor_id = first_ts.actor_id;
        let mut events = Vec::new();
        let assets = self.active_assets();

        let reparent_path = |old: &TagPath| -> Result<Option<TagPath>> {
            if old == target {
                return Ok(None);
            }
            let Some(suffix) = old
                .as_str()
                .strip_prefix(target.as_str())
                .and_then(|s| s.strip_prefix('|'))
            else {
                return Ok(None);
            };
            let new_p = match target.parent() {
                Some(p) => TagPath::parse(&format!("{p}|{suffix}"))?,
                None => TagPath::parse(suffix)?,
            };
            Ok(Some(new_p))
        };

        for asset in &assets {
            for tag in &asset.metadata.tags {
                if !tag.is_in_subtree(target) {
                    continue;
                }
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::RemoveTag {
                        asset_id: asset.id,
                        tag: tag.clone(),
                    },
                )?);
                if mode == DeleteTagMode::ReparentChildren
                    && let Some(promoted) = reparent_path(tag)?
                {
                    events.push(CatalogEvent::with_batch(
                        clock.tick(now_ms),
                        batch_id.clone(),
                        CatalogOp::AddTag {
                            asset_id: asset.id,
                            tag: promoted,
                        },
                    )?);
                }
            }
            for (key, entry) in &asset.metadata.typed_tags {
                if key.namespace() != "kw" {
                    continue;
                }
                let Ok(tp) = TagPath::parse(key.name()) else {
                    continue;
                };
                if !tp.is_in_subtree(target) {
                    continue;
                }
                let action = match entry.provenance {
                    TagProvenance::Auto { .. } => TypedTagProvenanceAction::Reject {
                        actor_id: actor_id.clone(),
                        reason: Some(RejectReason::DismissedAutoTag),
                    },
                    _ => TypedTagProvenanceAction::Remove,
                };
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::EditTypedTagProvenance {
                        asset_id: asset.id,
                        key: key.clone(),
                        action,
                    },
                )?);
                if mode == DeleteTagMode::ReparentChildren
                    && let Some(promoted) = reparent_path(&tp)?
                    && let Ok(dst_key) = TagKey::new("kw", promoted.as_str())
                {
                    events.push(CatalogEvent::with_batch(
                        clock.tick(now_ms),
                        batch_id.clone(),
                        CatalogOp::SetTypedTag {
                            asset_id: asset.id,
                            key: dst_key,
                            value: Some(TagValue::Keyword {
                                value: promoted.as_str().to_owned(),
                            }),
                            provenance: entry.provenance.clone(),
                        },
                    )?);
                }
            }
        }

        self.apply_events(&events)?;
        Ok(events)
    }

    fn rewrite_tag_subtree(
        &mut self,
        clock: &mut HlcClock,
        now_ms: i64,
        source: &TagPath,
        target_raw: &TagPath,
        on_collision: TagCollisionPolicy,
        op_name: &str,
    ) -> Result<Vec<CatalogEvent>> {
        let resolved_target = if self.has_tag_in_subtree(target_raw) {
            match on_collision {
                TagCollisionPolicy::Reject => {
                    return Err(CatalogError::Conflict(format!(
                        "target tag path '{target_raw}' already exists"
                    )));
                }
                TagCollisionPolicy::Merge => target_raw.clone(),
                TagCollisionPolicy::Rename(ref alt_leaf) => {
                    let trimmed = alt_leaf.trim();
                    if trimmed.is_empty()
                        || trimmed.contains('|')
                        || trimmed.len() > 256
                        || trimmed.chars().any(char::is_control)
                    {
                        return Err(CatalogError::invalid_field(
                            "tag.leaf",
                            "rename leaf must be non-empty without '|' or control characters",
                        ));
                    }
                    let alt = match target_raw.parent() {
                        Some(p) => TagPath::parse(&format!("{p}|{trimmed}"))?,
                        None => TagPath::parse(trimmed)?,
                    };
                    if self.has_tag_in_subtree(&alt) {
                        return Err(CatalogError::Conflict(format!(
                            "renamed tag path '{alt}' already exists"
                        )));
                    }
                    alt
                }
            }
        } else {
            target_raw.clone()
        };

        let rewrite_path = |old: &TagPath| -> Result<TagPath> {
            if old == source {
                return Ok(resolved_target.clone());
            }
            let suffix = old
                .as_str()
                .strip_prefix(source.as_str())
                .and_then(|s| s.strip_prefix('|'))
                .ok_or_else(|| {
                    CatalogError::invalid_field("tag", format!("'{old}' not under '{source}'"))
                })?;
            TagPath::parse(&format!("{resolved_target}|{suffix}"))
        };

        let first_ts = clock.tick(now_ms);
        let batch_id = BatchId::generate(
            &first_ts.actor_id,
            first_ts.wall_ms,
            first_ts.logical,
            op_name,
        );
        let mut events = Vec::new();
        let assets = self.active_assets();
        for asset in &assets {
            for tag in &asset.metadata.tags {
                if !tag.is_in_subtree(source) {
                    continue;
                }
                let new_tag = rewrite_path(tag)?;
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::RemoveTag {
                        asset_id: asset.id,
                        tag: tag.clone(),
                    },
                )?);
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::AddTag {
                        asset_id: asset.id,
                        tag: new_tag,
                    },
                )?);
            }
            for (key, entry) in &asset.metadata.typed_tags {
                if key.namespace() != "kw" {
                    continue;
                }
                let Ok(tp) = TagPath::parse(key.name()) else {
                    continue;
                };
                if !tp.is_in_subtree(source) {
                    continue;
                }
                let new_tp = rewrite_path(&tp)?;
                let dst_key = TagKey::new("kw", new_tp.as_str())?;
                let dst_has_human = asset
                    .metadata
                    .typed_tags
                    .get(&dst_key)
                    .is_some_and(|e| matches!(e.provenance, TagProvenance::Human { .. }));
                let dst_rejected = asset.metadata.rejected_tags.contains_key(&dst_key);
                let src_is_auto = matches!(entry.provenance, TagProvenance::Auto { .. });
                if !(src_is_auto && (dst_has_human || dst_rejected)) {
                    events.push(CatalogEvent::with_batch(
                        clock.tick(now_ms),
                        batch_id.clone(),
                        CatalogOp::SetTypedTag {
                            asset_id: asset.id,
                            key: dst_key,
                            value: Some(TagValue::Keyword {
                                value: new_tp.as_str().to_owned(),
                            }),
                            provenance: entry.provenance.clone(),
                        },
                    )?);
                }
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::EditTypedTagProvenance {
                        asset_id: asset.id,
                        key: key.clone(),
                        action: TypedTagProvenanceAction::Remove,
                    },
                )?);
            }
        }
        self.append_smart_collection_tag_updates(
            clock,
            now_ms,
            &batch_id,
            (source, &resolved_target, true),
            &mut events,
        )?;
        self.apply_events(&events)?;
        Ok(events)
    }

    fn append_smart_collection_tag_updates(
        &self,
        clock: &mut HlcClock,
        now_ms: i64,
        batch_id: &BatchId,
        (source, target, include_subtree): (&TagPath, &TagPath, bool),
        events: &mut Vec<CatalogEvent>,
    ) -> Result<()> {
        for col in self.active_collections() {
            if let CollectionKind::Smart { ref query } = col.kind {
                let (updated, changed) =
                    rewrite_predicate_tag(query, source, target, include_subtree)?;
                if changed {
                    events.push(CatalogEvent::with_batch(
                        clock.tick(now_ms),
                        batch_id.clone(),
                        CatalogOp::UpsertCollection {
                            id: col.id.clone(),
                            name: col.name.clone(),
                            parent_id: col.parent_id.clone(),
                            role: col.role,
                            sort_order: col.sort_order,
                            smart_query: Some(updated),
                        },
                    )?);
                }
            }
        }
        Ok(())
    }
}

fn rewrite_predicate_tag(
    pred: &SmartPredicate,
    source: &TagPath,
    target: &TagPath,
    include_subtree: bool,
) -> Result<(SmartPredicate, bool)> {
    let rewrite_tp = |tp: &TagPath| -> Result<Option<TagPath>> {
        if tp == source {
            return Ok(Some(target.clone()));
        }
        if include_subtree
            && let Some(suffix) = tp
                .as_str()
                .strip_prefix(source.as_str())
                .and_then(|s| s.strip_prefix('|'))
        {
            return Ok(Some(TagPath::parse(&format!("{target}|{suffix}"))?));
        }
        Ok(None)
    };
    match pred {
        SmartPredicate::And(list) => {
            let mut changed = false;
            let mut out = Vec::with_capacity(list.len());
            for p in list {
                let (np, c) = rewrite_predicate_tag(p, source, target, include_subtree)?;
                changed |= c;
                out.push(np);
            }
            Ok((SmartPredicate::And(out), changed))
        }
        SmartPredicate::Or(list) => {
            let mut changed = false;
            let mut out = Vec::with_capacity(list.len());
            for p in list {
                let (np, c) = rewrite_predicate_tag(p, source, target, include_subtree)?;
                changed |= c;
                out.push(np);
            }
            Ok((SmartPredicate::Or(out), changed))
        }
        SmartPredicate::Not(inner) => {
            let (np, c) = rewrite_predicate_tag(inner, source, target, include_subtree)?;
            Ok((SmartPredicate::Not(Box::new(np)), c))
        }
        SmartPredicate::HasTag(tp) => match rewrite_tp(tp)? {
            Some(ntp) => Ok((SmartPredicate::HasTag(ntp), true)),
            None => Ok((pred.clone(), false)),
        },
        SmartPredicate::TagSubtree(tp) => match rewrite_tp(tp)? {
            Some(ntp) => Ok((SmartPredicate::TagSubtree(ntp), true)),
            None => Ok((pred.clone(), false)),
        },
        SmartPredicate::KeywordMatch {
            key,
            mode,
            value,
            provenance,
        } if key.namespace() == "kw" => {
            if let Ok(tp) = TagPath::parse(value)
                && let Some(ntp) = rewrite_tp(&tp)?
            {
                return Ok((
                    SmartPredicate::KeywordMatch {
                        key: key.clone(),
                        mode: *mode,
                        value: ntp.as_str().to_owned(),
                        provenance: *provenance,
                    },
                    true,
                ));
            }
            Ok((pred.clone(), false))
        }
        _ => Ok((pred.clone(), false)),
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
