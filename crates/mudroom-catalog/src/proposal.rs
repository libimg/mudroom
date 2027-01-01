//! Staged proposal model (`local.sqlite`), CAS `BaseRev` diffing, and atomic `Accept` planning.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

use mudroom_core::{AssetId, WorkspaceDocKey};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    crdt::{CatalogEvent, CatalogOp, CatalogState, HlcClock, HlcTimestamp},
    edit::ConflictPolicy,
    error::{CatalogError, Result},
    model::{
        ActorId, AssetKey, BatchId, BatchMeta, BatchPriorAssetField, BatchPriorCollection,
        BatchPriorVariant, CollectionId, CollectionKind, CollectionRole, ColorLabel, Flag,
        PriorAssetFieldValue, PriorCollectionState, ProposalId, Rating, SmartPredicate, TagKey,
        TagPath, TagProvenance, TagValue, Variant, VariantId, VariantRef,
    },
};

/// Percent-encoding set for `TargetRegisterKey` canonical string segments.
/// Keeps `[A-Za-z0-9._|-]` literal and escapes `:` / `%` / whitespace / control chars.
const KEY_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'%')
    .add(b':')
    .add(b'/')
    .add(b'\\')
    .add(b'?')
    .add(b'#')
    .add(b'&')
    .add(b'=')
    .add(b'+');

const fn is_false(b: &bool) -> bool {
    !*b
}

/// Expected CRDT revision captured at read/stage time for optimistic CAS conflict detection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "rev", rename_all = "snake_case")]
pub enum BaseRev {
    /// Target register (or variant) did not exist at read/stage time.
    Absent,
    /// Single-register LWW HLC timestamp (or max register timestamp for compound metadata).
    Lww(HlcTimestamp),
    /// Multi-value variant recipe head revisions matching `CatalogOp::{Upsert,Remove}Variant.base_revs`.
    VariantHeads(Vec<HlcTimestamp>),
}

impl BaseRev {
    /// Returns true if `self` matches `live` (normalizing `VariantHeads` ordering/duplicates).
    pub fn matches(&self, live: &Self) -> bool {
        match (self, live) {
            (Self::Absent, Self::Absent) => true,
            (Self::Lww(a), Self::Lww(b)) => a == b,
            (Self::VariantHeads(a), Self::VariantHeads(b)) => {
                let mut na = a.clone();
                na.sort();
                na.dedup();
                let mut nb = b.clone();
                nb.sort();
                nb.dedup();
                !na.is_empty() && na == nb
            }
            _ => false,
        }
    }
}

/// Lifecycle state of a [`StagedProposal`] in `local.sqlite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProposalStatus {
    /// Staged locally in `local.sqlite` (not yet emitted into `library.sqlite` or sync logs).
    Staged,
    /// Accepted and committed into `library.sqlite` under `batch_id`.
    Applied {
        /// Emitted CRDT `BatchId`.
        batch_id: BatchId,
        /// UTC unix ms when accepted.
        applied_at_ms: i64,
    },
    /// Discarded by the user without mutating `library.sqlite`.
    Discarded {
        /// UTC unix ms when discarded.
        discarded_at_ms: i64,
    },
    /// Applied batch was subsequently undone via `undo_batch` (`undo_batch_id`).
    Reverted {
        /// Original applied `BatchId`.
        batch_id: BatchId,
        /// Compensating undo `BatchId`.
        undo_batch_id: BatchId,
        /// UTC unix ms when reverted.
        reverted_at_ms: i64,
    },
}

impl ProposalStatus {
    /// Canonical lowercase status discriminant stored in `local.sqlite` (`staged_proposals.status_kind`).
    pub const fn status_kind(&self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Applied { .. } => "applied",
            Self::Discarded { .. } => "discarded",
            Self::Reverted { .. } => "reverted",
        }
    }
}

/// Provenance describing how a [`StagedProposal`] was generated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProposalSource {
    /// Ephemeral `⌘K` / ad-hoc Code Mode prompt synthesis.
    AdHocPrompt {
        /// User prompt text.
        prompt: String,
        /// Optional model identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// BLAKE3 hex digest of the executed script.
        script_blake3: String,
    },
    /// Saved workflow invocation (`mud run` / `⌘K` workflow).
    SavedWorkflow {
        /// Workflow document ID.
        workflow_id: String,
        /// Canonical JSON parameters passed to the workflow.
        params_json: String,
        /// BLAKE3 hex digest of the executed workflow script.
        script_blake3: String,
    },
    /// Direct CLI/host-RPC script invocation.
    CliScript {
        /// Script path or source hint.
        path_hint: String,
        /// BLAKE3 hex digest of the executed script.
        script_blake3: String,
    },
}

impl ProposalSource {
    /// Validates source text bounds (rejecting NUL bytes and empty digests).
    pub fn validate(&self) -> Result<()> {
        let check_non_empty_text = |field: &str, s: &str, max_bytes: usize| -> Result<()> {
            if s.trim().is_empty() || s.len() > max_bytes || s.contains('\0') {
                return Err(CatalogError::invalid_field(
                    field,
                    format!("must be non-empty, <= {max_bytes} bytes, and contain no NUL"),
                ));
            }
            Ok(())
        };
        match self {
            Self::AdHocPrompt {
                prompt,
                model,
                script_blake3,
            } => {
                check_non_empty_text("proposal.source.prompt", prompt, 65536)?;
                if let Some(m) = model {
                    check_non_empty_text("proposal.source.model", m, 256)?;
                }
                check_non_empty_text("proposal.source.script_blake3", script_blake3, 128)
            }
            Self::SavedWorkflow {
                workflow_id,
                params_json,
                script_blake3,
            } => {
                check_non_empty_text("proposal.source.workflow_id", workflow_id, 256)?;
                if params_json.len() > 262_144 || params_json.contains('\0') {
                    return Err(CatalogError::invalid_field(
                        "proposal.source.params_json",
                        "exceeds 256 KiB or contains NUL",
                    ));
                }
                check_non_empty_text("proposal.source.script_blake3", script_blake3, 128)
            }
            Self::CliScript {
                path_hint,
                script_blake3,
            } => {
                check_non_empty_text("proposal.source.path_hint", path_hint, 1024)?;
                check_non_empty_text("proposal.source.script_blake3", script_blake3, 128)
            }
        }
    }
}

/// Canonical register key identifying a single target register in [`CatalogState`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TargetRegisterKey {
    /// `asset:<hex>:rating`
    AssetRating { asset_id: AssetId },
    /// `asset:<hex>:flag`
    AssetFlag { asset_id: AssetId },
    /// `asset:<hex>:color_label`
    AssetColorLabel { asset_id: AssetId },
    /// `asset:<hex>:title`
    AssetTitle { asset_id: AssetId },
    /// `asset:<hex>:description`
    AssetDescription { asset_id: AssetId },
    /// `asset:<hex>:tag:<pct(tag)>`
    AssetTag { asset_id: AssetId, tag: TagPath },
    /// `asset:<hex>:typed_tag:<pct(key)>`
    AssetTypedTag { asset_id: AssetId, key: TagKey },
    /// `asset:<hex>:variant:<pct(variant_id)>`
    AssetVariant {
        asset_id: AssetId,
        variant_id: VariantId,
    },
    /// `collection:<pct(collection_id)>`
    Collection { collection_id: CollectionId },
    /// `collection_item:<pct(collection_id)>:<hex>:<pct(variant_id)>`
    CollectionItem {
        collection_id: CollectionId,
        item: VariantRef,
    },
    /// `workspace_doc:<pct(namespace)>:<pct(doc_id)>`
    WorkspaceDoc { namespace: String, doc_id: String },
}

fn pct_encode(s: &str) -> String {
    utf8_percent_encode(s, KEY_SEGMENT_ENCODE_SET).to_string()
}

fn pct_decode(s: &str) -> Result<String> {
    percent_decode_str(s)
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|e| CatalogError::invalid_field("target_register_key", e.to_string()))
}

impl TargetRegisterKey {
    /// Returns the canonical string form used in JSON maps and conflict reports.
    pub fn canonical_string(&self) -> String {
        match self {
            Self::AssetRating { asset_id } => format!("asset:{}:rating", asset_id.to_hex()),
            Self::AssetFlag { asset_id } => format!("asset:{}:flag", asset_id.to_hex()),
            Self::AssetColorLabel { asset_id } => {
                format!("asset:{}:color_label", asset_id.to_hex())
            }
            Self::AssetTitle { asset_id } => format!("asset:{}:title", asset_id.to_hex()),
            Self::AssetDescription { asset_id } => {
                format!("asset:{}:description", asset_id.to_hex())
            }
            Self::AssetTag { asset_id, tag } => {
                format!(
                    "asset:{}:tag:{}",
                    asset_id.to_hex(),
                    pct_encode(tag.as_str())
                )
            }
            Self::AssetTypedTag { asset_id, key } => format!(
                "asset:{}:typed_tag:{}",
                asset_id.to_hex(),
                pct_encode(&key.canonical_key())
            ),
            Self::AssetVariant {
                asset_id,
                variant_id,
            } => format!(
                "asset:{}:variant:{}",
                asset_id.to_hex(),
                pct_encode(variant_id.as_str())
            ),
            Self::Collection { collection_id } => {
                format!("collection:{}", pct_encode(collection_id.as_str()))
            }
            Self::CollectionItem {
                collection_id,
                item,
            } => format!(
                "collection_item:{}:{}:{}",
                pct_encode(collection_id.as_str()),
                item.asset_id.to_hex(),
                pct_encode(item.variant_id.as_str())
            ),
            Self::WorkspaceDoc { namespace, doc_id } => {
                format!(
                    "workspace_doc:{}:{}",
                    pct_encode(namespace),
                    pct_encode(doc_id)
                )
            }
        }
    }

    /// Parses a canonical [`TargetRegisterKey`] string.
    pub fn parse(input: &str) -> Result<Self> {
        let parts: Vec<&str> = input.split(':').collect();
        match parts.as_slice() {
            ["asset", aid_hex, "rating"] => Ok(Self::AssetRating {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
            }),
            ["asset", aid_hex, "flag"] => Ok(Self::AssetFlag {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
            }),
            ["asset", aid_hex, "color_label"] => Ok(Self::AssetColorLabel {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
            }),
            ["asset", aid_hex, "title"] => Ok(Self::AssetTitle {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
            }),
            ["asset", aid_hex, "description"] => Ok(Self::AssetDescription {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
            }),
            ["asset", aid_hex, "tag", tag_enc] => Ok(Self::AssetTag {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
                tag: TagPath::parse(&pct_decode(tag_enc)?)?,
            }),
            ["asset", aid_hex, "typed_tag", key_enc] => Ok(Self::AssetTypedTag {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
                key: TagKey::parse_wire(&pct_decode(key_enc)?)?,
            }),
            ["asset", aid_hex, "variant", vid_enc] => Ok(Self::AssetVariant {
                asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?,
                variant_id: VariantId::parse(&pct_decode(vid_enc)?)?,
            }),
            ["collection", cid_enc] => Ok(Self::Collection {
                collection_id: CollectionId::parse(&pct_decode(cid_enc)?)?,
            }),
            ["collection_item", cid_enc, aid_hex, vid_enc] => Ok(Self::CollectionItem {
                collection_id: CollectionId::parse(&pct_decode(cid_enc)?)?,
                item: VariantRef {
                    asset_id: AssetId::from_hex(aid_hex).map_err(|e| {
                        CatalogError::invalid_field("target_register_key", e.to_string())
                    })?,
                    variant_id: VariantId::parse(&pct_decode(vid_enc)?)?,
                },
            }),
            ["workspace_doc", ns_enc, doc_enc] => {
                let namespace = pct_decode(ns_enc)?;
                let doc_id = pct_decode(doc_enc)?;
                WorkspaceDocKey::new(namespace.clone(), doc_id.clone()).map_err(|e| {
                    CatalogError::invalid_field("target_register_key", e.to_string())
                })?;
                Ok(Self::WorkspaceDoc { namespace, doc_id })
            }
            _ => Err(CatalogError::invalid_field(
                "target_register_key",
                format!("unrecognized target register key '{input}'"),
            )),
        }
    }

    /// Resolves any `asset_id` in this key through `state.resolve_alias_id`.
    pub fn resolve_alias(&self, state: &CatalogState) -> Self {
        match self {
            Self::AssetRating { asset_id } => Self::AssetRating {
                asset_id: state.resolve_alias_id(*asset_id),
            },
            Self::AssetFlag { asset_id } => Self::AssetFlag {
                asset_id: state.resolve_alias_id(*asset_id),
            },
            Self::AssetColorLabel { asset_id } => Self::AssetColorLabel {
                asset_id: state.resolve_alias_id(*asset_id),
            },
            Self::AssetTitle { asset_id } => Self::AssetTitle {
                asset_id: state.resolve_alias_id(*asset_id),
            },
            Self::AssetDescription { asset_id } => Self::AssetDescription {
                asset_id: state.resolve_alias_id(*asset_id),
            },
            Self::AssetTag { asset_id, tag } => Self::AssetTag {
                asset_id: state.resolve_alias_id(*asset_id),
                tag: tag.clone(),
            },
            Self::AssetTypedTag { asset_id, key } => Self::AssetTypedTag {
                asset_id: state.resolve_alias_id(*asset_id),
                key: key.clone(),
            },
            Self::AssetVariant {
                asset_id,
                variant_id,
            } => Self::AssetVariant {
                asset_id: state.resolve_alias_id(*asset_id),
                variant_id: variant_id.clone(),
            },
            Self::Collection { collection_id } => Self::Collection {
                collection_id: collection_id.clone(),
            },
            Self::CollectionItem {
                collection_id,
                item,
            } => Self::CollectionItem {
                collection_id: collection_id.clone(),
                item: VariantRef {
                    asset_id: state.resolve_alias_id(item.asset_id),
                    variant_id: item.variant_id.clone(),
                },
            },
            Self::WorkspaceDoc { namespace, doc_id } => Self::WorkspaceDoc {
                namespace: namespace.clone(),
                doc_id: doc_id.clone(),
            },
        }
    }
}

impl Ord for TargetRegisterKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.canonical_string().cmp(&other.canonical_string())
    }
}

impl PartialOrd for TargetRegisterKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for TargetRegisterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_string())
    }
}

impl FromStr for TargetRegisterKey {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl TryFrom<String> for TargetRegisterKey {
    type Error = CatalogError;
    fn try_from(s: String) -> Result<Self> {
        Self::parse(&s)
    }
}

impl From<TargetRegisterKey> for String {
    fn from(k: TargetRegisterKey) -> Self {
        k.canonical_string()
    }
}

/// Staged mutation operations supported by Mudroom Code Mode v1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ProposedOp {
    /// Sets star rating (`-1..=5`).
    SetRating { asset_id: AssetId, rating: Rating },
    /// Sets pick/reject flag.
    SetFlag { asset_id: AssetId, flag: Flag },
    /// Sets or clears color label.
    SetColorLabel {
        asset_id: AssetId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<ColorLabel>,
    },
    /// Sets or clears `dc:title`.
    SetTitle {
        asset_id: AssetId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Sets or clears `dc:description`.
    SetDescription {
        asset_id: AssetId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// Sets or clears a typed tag (`TagProvenance::Auto` promotes to `Human` on `Accept` unless `keep_auto`).
    SetTypedTag {
        asset_id: AssetId,
        key: TagKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<TagValue>,
        provenance: TagProvenance,
        #[serde(default, skip_serializing_if = "is_false")]
        keep_auto: bool,
    },
    /// Adds a hierarchical keyword tag (`A|B|C`).
    AddTag { asset_id: AssetId, tag: TagPath },
    /// Removes a hierarchical keyword tag.
    RemoveTag { asset_id: AssetId, tag: TagPath },
    /// Creates or updates a collection node.
    UpsertCollection {
        id: CollectionId,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<CollectionId>,
        role: CollectionRole,
        #[serde(default)]
        sort_order: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        smart_query: Option<SmartPredicate>,
    },
    /// Inserts or reorders a `(asset_id, variant_id)` item in a static collection.
    AddCollectionItem {
        collection_id: CollectionId,
        item: VariantRef,
        order_key: f64,
    },
    /// Removes an item from a static collection.
    RemoveCollectionItem {
        collection_id: CollectionId,
        item: VariantRef,
    },
    /// Creates or updates a non-destructive edit variant on an asset.
    UpsertVariant {
        asset_id: AssetId,
        variant: Box<Variant>,
    },
    /// Removes (tombstones) a virtual-copy variant.
    RemoveVariant {
        asset_id: AssetId,
        variant_id: VariantId,
    },
}

impl ProposedOp {
    /// Returns the raw (un-aliased) [`TargetRegisterKey`] for this operation.
    pub fn target_key(&self) -> TargetRegisterKey {
        match self {
            Self::SetRating { asset_id, .. } => TargetRegisterKey::AssetRating {
                asset_id: *asset_id,
            },
            Self::SetFlag { asset_id, .. } => TargetRegisterKey::AssetFlag {
                asset_id: *asset_id,
            },
            Self::SetColorLabel { asset_id, .. } => TargetRegisterKey::AssetColorLabel {
                asset_id: *asset_id,
            },
            Self::SetTitle { asset_id, .. } => TargetRegisterKey::AssetTitle {
                asset_id: *asset_id,
            },
            Self::SetDescription { asset_id, .. } => TargetRegisterKey::AssetDescription {
                asset_id: *asset_id,
            },
            Self::SetTypedTag { asset_id, key, .. } => TargetRegisterKey::AssetTypedTag {
                asset_id: *asset_id,
                key: key.clone(),
            },
            Self::AddTag { asset_id, tag } | Self::RemoveTag { asset_id, tag } => {
                TargetRegisterKey::AssetTag {
                    asset_id: *asset_id,
                    tag: tag.clone(),
                }
            }
            Self::UpsertCollection { id, .. } => TargetRegisterKey::Collection {
                collection_id: id.clone(),
            },
            Self::AddCollectionItem {
                collection_id,
                item,
                ..
            }
            | Self::RemoveCollectionItem {
                collection_id,
                item,
            } => TargetRegisterKey::CollectionItem {
                collection_id: collection_id.clone(),
                item: item.clone(),
            },
            Self::UpsertVariant { asset_id, variant } => TargetRegisterKey::AssetVariant {
                asset_id: *asset_id,
                variant_id: variant.id.clone(),
            },
            Self::RemoveVariant {
                asset_id,
                variant_id,
            } => TargetRegisterKey::AssetVariant {
                asset_id: *asset_id,
                variant_id: variant_id.clone(),
            },
        }
    }

    /// Returns the alias-resolved [`TargetRegisterKey`] against `state`.
    pub fn resolved_target_key(&self, state: &CatalogState) -> TargetRegisterKey {
        self.target_key().resolve_alias(state)
    }

    /// Returns the canonical op name for diffs.
    pub const fn op_kind(&self) -> &'static str {
        match self {
            Self::SetRating { .. } => "set_rating",
            Self::SetFlag { .. } => "set_flag",
            Self::SetColorLabel { .. } => "set_color_label",
            Self::SetTitle { .. } => "set_title",
            Self::SetDescription { .. } => "set_description",
            Self::SetTypedTag { .. } => "set_typed_tag",
            Self::AddTag { .. } => "add_tag",
            Self::RemoveTag { .. } => "remove_tag",
            Self::UpsertCollection { .. } => "upsert_collection",
            Self::AddCollectionItem { .. } => "add_collection_item",
            Self::RemoveCollectionItem { .. } => "remove_collection_item",
            Self::UpsertVariant { .. } => "upsert_variant",
            Self::RemoveVariant { .. } => "remove_variant",
        }
    }

    /// Validates operation payload invariants.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::SetTitle { title: Some(t), .. } => {
                if t.len() > 4096 || t.contains('\0') {
                    return Err(CatalogError::invalid_field(
                        "proposed_op.title",
                        "exceeds 4096 bytes or contains NUL",
                    ));
                }
                Ok(())
            }
            Self::SetDescription {
                description: Some(d),
                ..
            } => {
                if d.len() > 65536 || d.contains('\0') {
                    return Err(CatalogError::invalid_field(
                        "proposed_op.description",
                        "exceeds 65536 bytes or contains NUL",
                    ));
                }
                Ok(())
            }
            Self::SetTypedTag {
                value, provenance, ..
            } => {
                if let Some(v) = value {
                    v.validate()?;
                }
                provenance.validate()
            }
            Self::UpsertCollection {
                name, smart_query, ..
            } => {
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err(CatalogError::invalid_field(
                        "proposed_op.collection.name",
                        "must be non-empty without control characters",
                    ));
                }
                if let Some(q) = smart_query {
                    q.validate()?;
                }
                Ok(())
            }
            Self::AddCollectionItem { order_key, .. } => {
                if !order_key.is_finite() {
                    return Err(CatalogError::invalid_field(
                        "proposed_op.order_key",
                        "must be finite",
                    ));
                }
                Ok(())
            }
            Self::UpsertVariant { variant, .. } => variant.validate(),
            _ => Ok(()),
        }
    }
}

/// Locally staged batch of candidate catalog mutations stored in `local.sqlite` until `Accept`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedProposal {
    /// Unique proposal ID (`"prop_<16hex>"`).
    pub proposal_id: ProposalId,
    /// Human-readable summary title.
    pub title: String,
    /// Acting local actor ID.
    pub actor_id: ActorId,
    /// Creation timestamp (UTC unix ms).
    pub created_wall_ms: i64,
    /// Current local lifecycle status.
    pub status: ProposalStatus,
    /// Workflow / prompt / script provenance.
    pub source: ProposalSource,
    /// Snapshotted at first read/query (or `stage_proposal()` if unread); never overwritten.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub base_revs: BTreeMap<TargetRegisterKey, BaseRev>,
    /// Ordered candidate mutations.
    pub ops: Vec<ProposedOp>,
    /// Optional informational notes produced by the script.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl StagedProposal {
    /// Validates title, source, ops, and notes invariants.
    pub fn validate(&self) -> Result<()> {
        if self.title.trim().is_empty()
            || self.title.len() > 512
            || self.title.chars().any(char::is_control)
        {
            return Err(CatalogError::invalid_field(
                "proposal.title",
                "must be 1..=512 bytes without control characters",
            ));
        }
        self.source.validate()?;
        for op in &self.ops {
            op.validate()?;
        }
        for note in &self.notes {
            if note.len() > 8192 || note.contains('\0') {
                return Err(CatalogError::invalid_field(
                    "proposal.notes",
                    "note exceeds 8192 bytes or contains NUL",
                ));
            }
        }
        Ok(())
    }

    /// Snapshots live [`BaseRev`] values from `state` for any op whose target key is not yet
    /// recorded in `self.base_revs` (never overwriting keys already captured at first read/query).
    pub fn snapshot_missing_base_revs(&mut self, state: &CatalogState) {
        for op in &self.ops {
            let raw_key = op.target_key();
            let canon_key = raw_key.resolve_alias(state);
            if self.base_revs.contains_key(&canon_key) || self.base_revs.contains_key(&raw_key) {
                continue;
            }
            let rev = capture_base_rev(state, &canon_key);
            self.base_revs.insert(canon_key, rev);
        }
    }
}

/// Captures the live [`BaseRev`] of a single [`TargetRegisterKey`] in `state`.
pub fn capture_base_rev(state: &CatalogState, key: &TargetRegisterKey) -> BaseRev {
    let resolved = key.resolve_alias(state);
    match &resolved {
        TargetRegisterKey::AssetRating { asset_id } => state
            .assets
            .get(&AssetKey(*asset_id))
            .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
            .and_then(|ac| ac.rating.as_ref())
            .map_or(BaseRev::Absent, |r| BaseRev::Lww(r.ts.clone())),
        TargetRegisterKey::AssetFlag { asset_id } => state
            .assets
            .get(&AssetKey(*asset_id))
            .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
            .and_then(|ac| ac.flag.as_ref())
            .map_or(BaseRev::Absent, |r| BaseRev::Lww(r.ts.clone())),
        TargetRegisterKey::AssetColorLabel { asset_id } => state
            .assets
            .get(&AssetKey(*asset_id))
            .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
            .and_then(|ac| ac.color_label.as_ref())
            .map_or(BaseRev::Absent, |r| BaseRev::Lww(r.ts.clone())),
        TargetRegisterKey::AssetTitle { asset_id } => state
            .assets
            .get(&AssetKey(*asset_id))
            .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
            .and_then(|ac| ac.title.as_ref())
            .map_or(BaseRev::Absent, |r| BaseRev::Lww(r.ts.clone())),
        TargetRegisterKey::AssetDescription { asset_id } => state
            .assets
            .get(&AssetKey(*asset_id))
            .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
            .and_then(|ac| ac.description.as_ref())
            .map_or(BaseRev::Absent, |r| BaseRev::Lww(r.ts.clone())),
        TargetRegisterKey::AssetTag { asset_id, tag } => state
            .assets
            .get(&AssetKey(*asset_id))
            .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
            .and_then(|ac| ac.tags.get(tag))
            .map_or(BaseRev::Absent, |r| BaseRev::Lww(r.ts.clone())),
        TargetRegisterKey::AssetTypedTag { asset_id, key } => {
            let Some(tc) = state
                .assets
                .get(&AssetKey(*asset_id))
                .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
                .and_then(|ac| ac.typed_tags.get(key))
            else {
                return BaseRev::Absent;
            };
            let max_ts = [
                tc.auto_reg.as_ref().map(|r| &r.ts),
                tc.human_reg.as_ref().map(|r| &r.ts),
            ]
            .into_iter()
            .flatten()
            .max()
            .cloned();
            max_ts.map_or(BaseRev::Absent, BaseRev::Lww)
        }
        TargetRegisterKey::AssetVariant {
            asset_id,
            variant_id,
        } => {
            let Some(vc) = state
                .assets
                .get(&AssetKey(*asset_id))
                .filter(|ac| ac.active.as_ref().is_some_and(|r| r.value))
                .and_then(|ac| ac.variants.get(variant_id))
            else {
                return BaseRev::Absent;
            };
            if !vc.recipe.heads.is_empty() {
                let heads: Vec<HlcTimestamp> = vc.recipe.heads.keys().cloned().collect();
                BaseRev::VariantHeads(heads)
            } else if !vc.recipe.has_v2_state() && vc.active.as_ref().is_some_and(|r| r.value) {
                vc.max_ts()
                    .map_or(BaseRev::Absent, |ts| BaseRev::VariantHeads(vec![ts]))
            } else {
                BaseRev::Absent
            }
        }
        TargetRegisterKey::Collection { collection_id } => {
            let Some(cc) = state.collections.get(collection_id) else {
                return BaseRev::Absent;
            };
            let max_ts = [
                cc.active.as_ref().map(|r| &r.ts),
                cc.name.as_ref().map(|r| &r.ts),
                cc.parent_id.as_ref().map(|r| &r.ts),
                cc.role.as_ref().map(|r| &r.ts),
                cc.sort_order.as_ref().map(|r| &r.ts),
                cc.smart_query.as_ref().map(|r| &r.ts),
            ]
            .into_iter()
            .flatten()
            .max()
            .cloned();
            max_ts.map_or(BaseRev::Absent, BaseRev::Lww)
        }
        TargetRegisterKey::CollectionItem {
            collection_id,
            item,
        } => state
            .collections
            .get(collection_id)
            .and_then(|cc| cc.items.get(item))
            .map_or(BaseRev::Absent, |r| BaseRev::Lww(r.ts.clone())),
        TargetRegisterKey::WorkspaceDoc { namespace, doc_id } => {
            let wk = WorkspaceDocKey {
                namespace: namespace.clone(),
                doc_id: doc_id.clone(),
            };
            let Some(wd) = state.workspace_docs.get(&wk) else {
                return BaseRev::Absent;
            };
            let max_ts = [
                wd.active.as_ref().map(|r| &r.ts),
                wd.doc.as_ref().map(|r| &r.ts),
            ]
            .into_iter()
            .flatten()
            .max()
            .cloned();
            max_ts.map_or(BaseRev::Absent, BaseRev::Lww)
        }
    }
}

/// Conflicted register detected between a staged proposal's [`BaseRev`] and live [`CatalogState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisterConflict {
    /// Canonical target register key.
    pub target_key: TargetRegisterKey,
    /// `BaseRev` recorded when the proposal read/staged this target.
    pub expected_base_rev: BaseRev,
    /// Current `BaseRev` in live `CatalogState`.
    pub live_rev: BaseRev,
    /// Current resolved value in live `CatalogState`.
    pub live_value: serde_json::Value,
    /// Proposed value from the staged op.
    pub proposed_value: serde_json::Value,
}

/// Single register diff row in [`ProposalDiff`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalDiffEntry {
    /// Canonical target register key.
    pub target_key: TargetRegisterKey,
    /// Operation discriminant (`"set_flag"`, `"upsert_variant"`, etc.).
    pub op_kind: String,
    /// Resolved live value before applying this proposal.
    pub before: serde_json::Value,
    /// Value that `Accept` would produce.
    pub after: serde_json::Value,
    /// True if the target asset/collection is tombstoned or missing (`StaleTarget`).
    #[serde(default)]
    pub stale_target: bool,
    /// Non-`None` when live `CatalogState` diverged from `proposal.base_revs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<RegisterConflict>,
}

/// Summary counters across a [`ProposalDiff`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalDiffCounts {
    pub total_ops: usize,
    pub picks: usize,
    pub rejects: usize,
    pub unflagged: usize,
    pub ratings_changed: usize,
    pub color_labels_changed: usize,
    pub text_fields_changed: usize,
    pub tags_added: usize,
    pub tags_removed: usize,
    pub typed_tags_changed: usize,
    pub collections_upserted: usize,
    pub collection_items_changed: usize,
    pub variants_created: usize,
    pub variants_updated: usize,
    pub variants_removed: usize,
    pub stale_targets: usize,
    pub conflicts: usize,
}

/// Computed live diff and conflict report for a [`StagedProposal`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalDiff {
    pub proposal_id: ProposalId,
    pub title: String,
    pub status: ProposalStatus,
    pub entries: Vec<ProposalDiffEntry>,
    pub counts: ProposalDiffCounts,
}

/// User-selected conflict override on `accept_proposal` (`KeepMine` | `TakeProposal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalConflictOverride {
    /// Keep the live user edit (`skip` this proposal op).
    KeepMine,
    /// Take the proposal's value (`force` overwrite even if live register changed).
    TakeProposal,
}

/// Skipped target because the underlying asset/collection was deleted or inactive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleProposalTarget {
    pub target_key: TargetRegisterKey,
    pub reason: String,
}

/// Report returned by [`crate::library::LibraryStore::accept_proposal`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcceptProposalReport {
    pub proposal_id: ProposalId,
    pub batch_id: BatchId,
    pub applied_ops: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<RegisterConflict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_conflicts: Vec<TargetRegisterKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_mine: Vec<TargetRegisterKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_targets: Vec<StaleProposalTarget>,
    /// True if `library.sqlite` had already committed this `proposal_id` (crash-safe replay).
    #[serde(default)]
    pub idempotent_replay: bool,
}

/// Coalesces multiple ops targeting the same resolved register key, keeping the final op per key
/// while preserving first-seen ordering so `UpsertCollection` precedes `AddCollectionItem`.
fn coalesce_ops(
    state: &CatalogState,
    ops: &[ProposedOp],
) -> Vec<(TargetRegisterKey, TargetRegisterKey, ProposedOp)> {
    let mut index_by_key: BTreeMap<TargetRegisterKey, usize> = BTreeMap::new();
    let mut out: Vec<(TargetRegisterKey, TargetRegisterKey, ProposedOp)> = Vec::new();
    for op in ops {
        let raw_key = op.target_key();
        let canon_key = raw_key.resolve_alias(state);
        if let Some(&idx) = index_by_key.get(&canon_key) {
            out[idx] = (raw_key, canon_key, op.clone());
        } else {
            index_by_key.insert(canon_key.clone(), out.len());
            out.push((raw_key, canon_key, op.clone()));
        }
    }
    out
}

fn lookup_expected_base_rev<'a>(
    proposal: &'a StagedProposal,
    canon_key: &TargetRegisterKey,
    raw_key: &TargetRegisterKey,
) -> Option<&'a BaseRev> {
    proposal
        .base_revs
        .get(canon_key)
        .or_else(|| proposal.base_revs.get(raw_key))
}

fn lookup_override(
    overrides: &BTreeMap<TargetRegisterKey, ProposalConflictOverride>,
    canon_key: &TargetRegisterKey,
    raw_key: &TargetRegisterKey,
) -> Option<ProposalConflictOverride> {
    overrides
        .get(canon_key)
        .copied()
        .or_else(|| overrides.get(raw_key).copied())
}

fn resolve_live_and_proposed_values(
    state: &CatalogState,
    op: &ProposedOp,
    effective_actor: &ActorId,
    created_collections: &BTreeSet<CollectionId>,
) -> (serde_json::Value, serde_json::Value, Option<String>) {
    match op {
        ProposedOp::SetRating { asset_id, rating } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    json!(rating.as_i8()),
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            (
                json!(asset.metadata.rating.as_i8()),
                json!(rating.as_i8()),
                None,
            )
        }
        ProposedOp::SetFlag { asset_id, flag } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    json!(flag.as_str()),
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            (
                json!(asset.metadata.flag.as_str()),
                json!(flag.as_str()),
                None,
            )
        }
        ProposedOp::SetColorLabel { asset_id, label } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    json!(label.as_ref().map(ColorLabel::as_str)),
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            (
                json!(asset.metadata.color_label.as_ref().map(ColorLabel::as_str)),
                json!(label.as_ref().map(ColorLabel::as_str)),
                None,
            )
        }
        ProposedOp::SetTitle { asset_id, title } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    json!(title),
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            (json!(asset.metadata.title), json!(title), None)
        }
        ProposedOp::SetDescription {
            asset_id,
            description,
        } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    json!(description),
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            (json!(asset.metadata.description), json!(description), None)
        }
        ProposedOp::SetTypedTag {
            asset_id,
            key,
            value,
            provenance,
            keep_auto,
        } => {
            let canon = state.resolve_alias_id(*asset_id);
            let eff_prov = match provenance {
                TagProvenance::Auto { .. } if !*keep_auto => TagProvenance::Human {
                    actor_id: effective_actor.clone(),
                },
                other => other.clone(),
            };
            let after = json!({
                "key": key.canonical_key(),
                "value": value,
                "provenance": eff_prov,
            });
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    after,
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            let before = if let Some(entry) = asset.metadata.typed_tags.get(key) {
                serde_json::to_value(entry).unwrap_or(serde_json::Value::Null)
            } else if let Some(rej) = asset.metadata.rejected_tags.get(key) {
                json!({ "key": key.canonical_key(), "rejected": rej })
            } else {
                serde_json::Value::Null
            };
            (before, after, None)
        }
        ProposedOp::AddTag { asset_id, tag } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    json!(true),
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            (json!(asset.metadata.tags.contains(tag)), json!(true), None)
        }
        ProposedOp::RemoveTag { asset_id, tag } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    json!(false),
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            (json!(asset.metadata.tags.contains(tag)), json!(false), None)
        }
        ProposedOp::UpsertCollection {
            id,
            name,
            parent_id,
            role,
            sort_order,
            smart_query,
        } => {
            let before = state
                .get_collection(id)
                .map(|c| serde_json::to_value(c).unwrap_or(serde_json::Value::Null))
                .unwrap_or(serde_json::Value::Null);
            let after = json!({
                "id": id,
                "name": name,
                "parent_id": parent_id,
                "role": role,
                "sort_order": sort_order,
                "smart_query": smart_query,
            });
            (before, after, None)
        }
        ProposedOp::AddCollectionItem {
            collection_id,
            item,
            order_key,
        } => {
            let canon = state.resolve_alias_id(item.asset_id);
            let norm_item = VariantRef {
                asset_id: canon,
                variant_id: item.variant_id.clone(),
            };
            let after = json!({ "present": true, "order_key": order_key });
            if state.get_asset(canon).is_none() {
                return (
                    serde_json::Value::Null,
                    after,
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            }
            if state.get_collection(collection_id).is_none()
                && !created_collections.contains(collection_id)
            {
                return (
                    serde_json::Value::Null,
                    after,
                    Some(format!(
                        "collection '{collection_id}' is deleted or missing"
                    )),
                );
            }
            let before = state
                .collections
                .get(collection_id)
                .and_then(|cc| cc.items.get(&norm_item))
                .and_then(|r| r.value.as_ref())
                .map_or(
                    json!({ "present": false }),
                    |st| json!({ "present": true, "order_key": st.order_key }),
                );
            (before, after, None)
        }
        ProposedOp::RemoveCollectionItem {
            collection_id,
            item,
        } => {
            let canon = state.resolve_alias_id(item.asset_id);
            let norm_item = VariantRef {
                asset_id: canon,
                variant_id: item.variant_id.clone(),
            };
            let after = json!({ "present": false });
            if state.get_asset(canon).is_none() {
                return (
                    serde_json::Value::Null,
                    after,
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            }
            let before = state
                .collections
                .get(collection_id)
                .and_then(|cc| cc.items.get(&norm_item))
                .and_then(|r| r.value.as_ref())
                .map_or(
                    json!({ "present": false }),
                    |st| json!({ "present": true, "order_key": st.order_key }),
                );
            (before, after, None)
        }
        ProposedOp::UpsertVariant { asset_id, variant } => {
            let canon = state.resolve_alias_id(*asset_id);
            let after = serde_json::to_value(variant).unwrap_or(serde_json::Value::Null);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    after,
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            let before = asset
                .variants
                .get(&variant.id)
                .map(|v| serde_json::to_value(v).unwrap_or(serde_json::Value::Null))
                .unwrap_or(serde_json::Value::Null);
            (before, after, None)
        }
        ProposedOp::RemoveVariant {
            asset_id,
            variant_id,
        } => {
            let canon = state.resolve_alias_id(*asset_id);
            let Some(asset) = state.get_asset(canon) else {
                return (
                    serde_json::Value::Null,
                    serde_json::Value::Null,
                    Some(format!("asset '{canon}' is deleted or missing")),
                );
            };
            let before = asset
                .variants
                .get(variant_id)
                .map(|v| serde_json::to_value(v).unwrap_or(serde_json::Value::Null))
                .unwrap_or(serde_json::Value::Null);
            (before, serde_json::Value::Null, None)
        }
    }
}

/// Pure function resolving live [`CatalogState`] values and CAS conflicts for a [`StagedProposal`].
pub fn compute_proposal_diff(state: &CatalogState, proposal: &StagedProposal) -> ProposalDiff {
    let coalesced = coalesce_ops(state, &proposal.ops);
    let created_collections: BTreeSet<CollectionId> = coalesced
        .iter()
        .filter_map(|(_, _, op)| match op {
            ProposedOp::UpsertCollection { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();

    let mut entries = Vec::with_capacity(coalesced.len());
    let mut counts = ProposalDiffCounts::default();

    for (raw_key, canon_key, op) in coalesced {
        let (before, after, stale_reason) =
            resolve_live_and_proposed_values(state, &op, &proposal.actor_id, &created_collections);
        let stale_target = stale_reason.is_some();
        if stale_target {
            counts.stale_targets += 1;
        }

        let live_rev = capture_base_rev(state, &canon_key);
        let conflict = if !stale_target
            && let Some(expected) = lookup_expected_base_rev(proposal, &canon_key, &raw_key)
            && !expected.matches(&live_rev)
        {
            counts.conflicts += 1;
            Some(RegisterConflict {
                target_key: canon_key.clone(),
                expected_base_rev: expected.clone(),
                live_rev,
                live_value: before.clone(),
                proposed_value: after.clone(),
            })
        } else {
            None
        };

        counts.total_ops += 1;
        match &op {
            ProposedOp::SetFlag { flag, .. } => match flag {
                Flag::Pick => counts.picks += 1,
                Flag::Reject => counts.rejects += 1,
                Flag::None => counts.unflagged += 1,
            },
            ProposedOp::SetRating { .. } => counts.ratings_changed += 1,
            ProposedOp::SetColorLabel { .. } => counts.color_labels_changed += 1,
            ProposedOp::SetTitle { .. } | ProposedOp::SetDescription { .. } => {
                counts.text_fields_changed += 1
            }
            ProposedOp::AddTag { .. } => counts.tags_added += 1,
            ProposedOp::RemoveTag { .. } => counts.tags_removed += 1,
            ProposedOp::SetTypedTag { .. } => counts.typed_tags_changed += 1,
            ProposedOp::UpsertCollection { .. } => counts.collections_upserted += 1,
            ProposedOp::AddCollectionItem { .. } | ProposedOp::RemoveCollectionItem { .. } => {
                counts.collection_items_changed += 1
            }
            ProposedOp::UpsertVariant { asset_id, variant } => {
                let canon = state.resolve_alias_id(*asset_id);
                let exists = state
                    .get_asset(canon)
                    .is_some_and(|a| a.variants.contains_key(&variant.id));
                if exists {
                    counts.variants_updated += 1;
                } else {
                    counts.variants_created += 1;
                }
            }
            ProposedOp::RemoveVariant { .. } => counts.variants_removed += 1,
        }

        entries.push(ProposalDiffEntry {
            target_key: canon_key,
            op_kind: op.op_kind().to_owned(),
            before,
            after,
            stale_target,
            conflict,
        });
    }

    ProposalDiff {
        proposal_id: proposal.proposal_id.clone(),
        title: proposal.title.clone(),
        status: proposal.status.clone(),
        entries,
        counts,
    }
}

/// Plans and applies an atomic CRDT batch for `proposal` against `state`, producing
/// `[CatalogOp::RecordBatchMeta, ...forward ops]` with full `prior_*` snapshots.
pub fn plan_accept_proposal(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    proposal: &StagedProposal,
    accepting_actor: &ActorId,
    policy: ConflictPolicy,
    overrides: &BTreeMap<TargetRegisterKey, ProposalConflictOverride>,
) -> Result<(Vec<CatalogEvent>, AcceptProposalReport)> {
    proposal.validate()?;
    let coalesced = coalesce_ops(state, &proposal.ops);
    let created_collections: BTreeSet<CollectionId> = coalesced
        .iter()
        .filter_map(|(_, _, op)| match op {
            ProposedOp::UpsertCollection { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();

    let mut conflicts: Vec<RegisterConflict> = Vec::new();
    let mut unresolved_conflicts: Vec<TargetRegisterKey> = Vec::new();
    let mut skipped_conflicts: Vec<TargetRegisterKey> = Vec::new();
    let mut kept_mine: Vec<TargetRegisterKey> = Vec::new();
    let mut stale_targets: Vec<StaleProposalTarget> = Vec::new();

    struct PlannedItem {
        op: ProposedOp,
        was_forced: bool,
    }
    let mut to_apply: Vec<PlannedItem> = Vec::new();

    for (raw_key, canon_key, op) in coalesced {
        let (before, after, stale_reason) =
            resolve_live_and_proposed_values(state, &op, accepting_actor, &created_collections);
        if let Some(reason) = stale_reason {
            stale_targets.push(StaleProposalTarget {
                target_key: canon_key,
                reason,
            });
            continue;
        }

        let live_rev = capture_base_rev(state, &canon_key);
        let has_conflict = if let Some(expected) =
            lookup_expected_base_rev(proposal, &canon_key, &raw_key)
            && !expected.matches(&live_rev)
        {
            conflicts.push(RegisterConflict {
                target_key: canon_key.clone(),
                expected_base_rev: expected.clone(),
                live_rev,
                live_value: before,
                proposed_value: after,
            });
            true
        } else {
            false
        };

        if has_conflict {
            match lookup_override(overrides, &canon_key, &raw_key) {
                Some(ProposalConflictOverride::KeepMine) => {
                    kept_mine.push(canon_key);
                    continue;
                }
                Some(ProposalConflictOverride::TakeProposal) => {
                    to_apply.push(PlannedItem {
                        op,
                        was_forced: true,
                    });
                }
                None => match policy {
                    ConflictPolicy::Abort => {
                        unresolved_conflicts.push(canon_key);
                    }
                    ConflictPolicy::Skip => {
                        skipped_conflicts.push(canon_key);
                    }
                    ConflictPolicy::Force => {
                        to_apply.push(PlannedItem {
                            op,
                            was_forced: true,
                        });
                    }
                },
            }
        } else {
            to_apply.push(PlannedItem {
                op,
                was_forced: false,
            });
        }
    }

    if !unresolved_conflicts.is_empty() {
        let key_list: Vec<String> = unresolved_conflicts
            .iter()
            .map(TargetRegisterKey::canonical_string)
            .collect();
        return Err(CatalogError::Conflict(format!(
            "cannot accept proposal '{}': {} conflicting register(s): {}",
            proposal.proposal_id,
            key_list.len(),
            key_list.join(", ")
        )));
    }

    let applied_collections: BTreeSet<CollectionId> = to_apply
        .iter()
        .filter_map(|item| match &item.op {
            ProposedOp::UpsertCollection { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    to_apply.retain(|item| {
        if let ProposedOp::AddCollectionItem { collection_id, .. } = &item.op
            && state.get_collection(collection_id).is_none()
            && !applied_collections.contains(collection_id)
        {
            stale_targets.push(StaleProposalTarget {
                target_key: item.op.resolved_target_key(state),
                reason: format!(
                    "collection '{collection_id}' is missing or its UpsertCollection was skipped"
                ),
            });
            return false;
        }
        true
    });

    let first_ts = clock.tick(now_ms);
    let actor_id = first_ts.actor_id.clone();
    let batch_id = BatchId::generate(
        &actor_id,
        first_ts.wall_ms,
        first_ts.logical,
        &format!("proposal:{}", proposal.proposal_id),
    );

    let mut prior_variants: Vec<BatchPriorVariant> = Vec::new();
    let mut prior_asset_fields: Vec<BatchPriorAssetField> = Vec::new();
    let mut prior_collections: Vec<BatchPriorCollection> = Vec::new();
    let mut forward_events: Vec<CatalogEvent> = Vec::new();
    let mut applied_ops = 0usize;

    for item in to_apply {
        match item.op {
            ProposedOp::SetRating { asset_id, rating } => {
                let canon = state.resolve_alias_id(asset_id);
                let ac = state.assets.get(&AssetKey(canon));
                let prior = ac.and_then(|a| a.rating.as_ref()).map(|r| r.value);
                let prior_rev = ac.and_then(|a| a.rating.as_ref()).map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::Rating { prior },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::SetRating {
                        asset_id: canon,
                        rating,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::SetFlag { asset_id, flag } => {
                let canon = state.resolve_alias_id(asset_id);
                let ac = state.assets.get(&AssetKey(canon));
                let prior = ac.and_then(|a| a.flag.as_ref()).map(|r| r.value);
                let prior_rev = ac.and_then(|a| a.flag.as_ref()).map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::Flag { prior },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::SetFlag {
                        asset_id: canon,
                        flag,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::SetColorLabel { asset_id, label } => {
                let canon = state.resolve_alias_id(asset_id);
                let ac = state.assets.get(&AssetKey(canon));
                let prior = ac
                    .and_then(|a| a.color_label.as_ref())
                    .and_then(|r| r.value.clone());
                let prior_rev = ac
                    .and_then(|a| a.color_label.as_ref())
                    .map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::ColorLabel { prior },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::SetColorLabel {
                        asset_id: canon,
                        label,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::SetTitle { asset_id, title } => {
                let canon = state.resolve_alias_id(asset_id);
                let ac = state.assets.get(&AssetKey(canon));
                let prior = ac
                    .and_then(|a| a.title.as_ref())
                    .and_then(|r| r.value.clone());
                let prior_rev = ac.and_then(|a| a.title.as_ref()).map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::Title { prior },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::SetTitle {
                        asset_id: canon,
                        title,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::SetDescription {
                asset_id,
                description,
            } => {
                let canon = state.resolve_alias_id(asset_id);
                let ac = state.assets.get(&AssetKey(canon));
                let prior = ac
                    .and_then(|a| a.description.as_ref())
                    .and_then(|r| r.value.clone());
                let prior_rev = ac
                    .and_then(|a| a.description.as_ref())
                    .map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::Description { prior },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::SetDescription {
                        asset_id: canon,
                        description,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::AddTag { asset_id, tag } => {
                let canon = state.resolve_alias_id(asset_id);
                let reg = state
                    .assets
                    .get(&AssetKey(canon))
                    .and_then(|a| a.tags.get(&tag));
                let prior_present = reg.is_some_and(|r| r.value);
                let prior_rev = reg.map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::Tag {
                        tag: tag.clone(),
                        prior_present,
                    },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::AddTag {
                        asset_id: canon,
                        tag,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::RemoveTag { asset_id, tag } => {
                let canon = state.resolve_alias_id(asset_id);
                let reg = state
                    .assets
                    .get(&AssetKey(canon))
                    .and_then(|a| a.tags.get(&tag));
                let prior_present = reg.is_some_and(|r| r.value);
                let prior_rev = reg.map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::Tag {
                        tag: tag.clone(),
                        prior_present,
                    },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::RemoveTag {
                        asset_id: canon,
                        tag,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::SetTypedTag {
                asset_id,
                key,
                value,
                provenance,
                keep_auto,
            } => {
                let canon = state.resolve_alias_id(asset_id);
                let tc = state
                    .assets
                    .get(&AssetKey(canon))
                    .and_then(|a| a.typed_tags.get(&key));
                let (prior_active, prior_rejected) = tc.map_or((None, None), |c| c.resolve(&key));
                let prior_rev = tc.and_then(|c| {
                    [
                        c.auto_reg.as_ref().map(|r| &r.ts),
                        c.human_reg.as_ref().map(|r| &r.ts),
                    ]
                    .into_iter()
                    .flatten()
                    .max()
                    .cloned()
                });
                let eff_prov = match provenance {
                    TagProvenance::Auto { .. } if !keep_auto => TagProvenance::Human {
                        actor_id: accepting_actor.clone(),
                    },
                    other => other,
                };
                let touched_human = !matches!(eff_prov, TagProvenance::Auto { .. });
                let touched_auto = matches!(eff_prov, TagProvenance::Auto { .. });
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::TypedTag {
                        key: key.clone(),
                        prior_active: prior_active.map(Box::new),
                        prior_rejected: prior_rejected.map(Box::new),
                        touched_human,
                        touched_auto,
                    },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::SetTypedTag {
                        asset_id: canon,
                        key,
                        value,
                        provenance: eff_prov,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::UpsertCollection {
                id,
                name,
                parent_id,
                role,
                sort_order,
                smart_query,
            } => {
                let cc = state.collections.get(&id);
                let prior = state.get_collection(&id).map(|c| {
                    let sq = match &c.kind {
                        CollectionKind::Smart { query } => Some(query.clone()),
                        _ => None,
                    };
                    PriorCollectionState {
                        name: c.name,
                        parent_id: c.parent_id,
                        role: c.role,
                        sort_order: c.sort_order,
                        smart_query: sq,
                    }
                });
                let prior_rev = cc.and_then(|c| {
                    [
                        c.active.as_ref().map(|r| &r.ts),
                        c.name.as_ref().map(|r| &r.ts),
                        c.parent_id.as_ref().map(|r| &r.ts),
                        c.role.as_ref().map(|r| &r.ts),
                        c.sort_order.as_ref().map(|r| &r.ts),
                        c.smart_query.as_ref().map(|r| &r.ts),
                    ]
                    .into_iter()
                    .flatten()
                    .max()
                    .cloned()
                });
                let ts = clock.tick(now_ms);
                prior_collections.push(BatchPriorCollection {
                    collection_id: id.clone(),
                    prior,
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::UpsertCollection {
                        id,
                        name,
                        parent_id,
                        role,
                        sort_order,
                        smart_query,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::AddCollectionItem {
                collection_id,
                item,
                order_key,
            } => {
                let canon = state.resolve_alias_id(item.asset_id);
                let norm_item = VariantRef {
                    asset_id: canon,
                    variant_id: item.variant_id.clone(),
                };
                let reg = state
                    .collections
                    .get(&collection_id)
                    .and_then(|cc| cc.items.get(&norm_item));
                let prior_order_key = reg.and_then(|r| r.value.as_ref().map(|st| st.order_key));
                let prior_rev = reg.map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::CollectionItem {
                        collection_id: collection_id.clone(),
                        variant_id: norm_item.variant_id.clone(),
                        prior_order_key,
                    },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::AddCollectionItem {
                        collection_id,
                        item: norm_item,
                        order_key,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::RemoveCollectionItem {
                collection_id,
                item,
            } => {
                let canon = state.resolve_alias_id(item.asset_id);
                let norm_item = VariantRef {
                    asset_id: canon,
                    variant_id: item.variant_id.clone(),
                };
                let reg = state
                    .collections
                    .get(&collection_id)
                    .and_then(|cc| cc.items.get(&norm_item));
                let prior_order_key = reg.and_then(|r| r.value.as_ref().map(|st| st.order_key));
                let prior_rev = reg.map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon,
                    value: PriorAssetFieldValue::CollectionItem {
                        collection_id: collection_id.clone(),
                        variant_id: norm_item.variant_id.clone(),
                        prior_order_key,
                    },
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::RemoveCollectionItem {
                        collection_id,
                        item: norm_item,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::UpsertVariant { asset_id, variant } => {
                let canon = state.resolve_alias_id(asset_id);
                let prior = state
                    .get_asset(canon)
                    .and_then(|a| a.variants.get(&variant.id).cloned());
                let prior_rev = state.winning_variant_head(canon, &variant.id);
                let base_revs = if item.was_forced {
                    state
                        .assets
                        .get(&AssetKey(canon))
                        .and_then(|ac| ac.variants.get(&variant.id))
                        .map(|vc| vc.recipe.heads.keys().cloned().collect())
                        .unwrap_or_default()
                } else {
                    state.winning_variant_base_revs(canon, &variant.id)
                };
                let ts = clock.tick(now_ms);
                prior_variants.push(BatchPriorVariant {
                    asset_id: canon,
                    variant_id: variant.id.clone(),
                    prior,
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::UpsertVariant {
                        asset_id: canon,
                        variant: *variant,
                        base_revs,
                    },
                )?);
                applied_ops += 1;
            }
            ProposedOp::RemoveVariant {
                asset_id,
                variant_id,
            } => {
                let canon = state.resolve_alias_id(asset_id);
                let prior = state
                    .get_asset(canon)
                    .and_then(|a| a.variants.get(&variant_id).cloned());
                let prior_rev = state.winning_variant_head(canon, &variant_id);
                let base_revs = if item.was_forced {
                    state
                        .assets
                        .get(&AssetKey(canon))
                        .and_then(|ac| ac.variants.get(&variant_id))
                        .map(|vc| vc.recipe.heads.keys().cloned().collect())
                        .unwrap_or_default()
                } else {
                    state.winning_variant_base_revs(canon, &variant_id)
                };
                let ts = clock.tick(now_ms);
                prior_variants.push(BatchPriorVariant {
                    asset_id: canon,
                    variant_id: variant_id.clone(),
                    prior,
                    prior_rev,
                    emitted_rev: Some(ts.clone()),
                });
                forward_events.push(CatalogEvent::with_batch(
                    ts,
                    batch_id.clone(),
                    CatalogOp::RemoveVariant {
                        asset_id: canon,
                        variant_id,
                        base_revs,
                    },
                )?);
                applied_ops += 1;
            }
        }
    }

    let meta_ts = clock.tick(now_ms);
    let meta = BatchMeta {
        batch_id: batch_id.clone(),
        actor_id,
        created_wall_ms: now_ms,
        command: format!(
            "proposal accept {}: {}",
            proposal.proposal_id, proposal.title
        ),
        query: None,
        target_variant: None,
        reverted_batch_id: None,
        target_count: applied_ops,
        prior_variants,
        prior_asset_fields,
        prior_collections,
        prior_workspace_docs: Vec::new(),
        proposal_id: Some(proposal.proposal_id.clone()),
    };

    let mut events = Vec::with_capacity(forward_events.len() + 1);
    events.push(CatalogEvent::with_batch(
        meta_ts,
        batch_id.clone(),
        CatalogOp::RecordBatchMeta { meta },
    )?);
    events.extend(forward_events);

    state.apply_events(&events)?;

    Ok((
        events,
        AcceptProposalReport {
            proposal_id: proposal.proposal_id.clone(),
            batch_id,
            applied_ops,
            conflicts,
            skipped_conflicts,
            kept_mine,
            stale_targets,
            idempotent_replay: false,
        },
    ))
}
