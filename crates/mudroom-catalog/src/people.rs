//! People search, normalized [`crate::model::RegionRect`], [`FaceRegion`], [`PersonRecord`], and
//! provenance-safe (`Auto` / `Human` / `Rejected`) cluster operations (`specs/people-search.md`).

use std::collections::BTreeMap;

use mudroom_core::AssetId;
use serde::{Deserialize, Serialize};

pub use crate::crdt::{
    AutoRegionProposal, FaceRegionCrdt, HumanRegionState, PersonCrdt, PersonDecision,
};
use crate::{
    crdt::{CatalogEvent, CatalogOp, CatalogState, HlcClock},
    error::Result,
    model::{
        ClusterId, FaceRegion, PersonId, PersonRecord, RegionId, RegionSplit, RegionSubject,
        RejectReason, TagProvenance,
    },
    xmp::XmpSidecar,
};

/// Summary of an unnamed automatic face cluster across the active catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeopleClusterSummary {
    /// Cluster identifier.
    pub cluster_id: ClusterId,
    /// Number of un-named regions in this cluster.
    pub region_count: usize,
    /// Distinct assets containing this cluster.
    pub asset_ids: Vec<AssetId>,
    /// Region references `(asset_id, region_id)` belonging to this cluster.
    pub region_refs: Vec<(AssetId, RegionId)>,
    /// Whether this cluster is explicitly hidden (`DismissCluster`).
    pub hidden: bool,
}

/// Summary of all named people and unnamed clusters across `state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeopleOverview {
    /// Active canonical people with resolved asset/region counts.
    pub people: Vec<PersonSummary>,
    /// Unnamed clusters sorted by region count descending.
    pub clusters: Vec<PeopleClusterSummary>,
}

/// Per-person summary entry with face and asset counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonSummary {
    /// Canonical person record.
    pub person: PersonRecord,
    /// Total resolved face regions attributed to this person.
    pub region_count: usize,
    /// Distinct active assets containing this person.
    pub asset_count: usize,
}

/// Computes a deterministic [`PeopleOverview`] across all active assets in `state`.
pub fn summarize_people_and_clusters(state: &CatalogState) -> PeopleOverview {
    let mut person_regions: BTreeMap<PersonId, usize> = BTreeMap::new();
    let mut person_names: BTreeMap<PersonId, String> = BTreeMap::new();
    let mut person_assets: BTreeMap<PersonId, Vec<AssetId>> = BTreeMap::new();
    let mut cluster_refs: BTreeMap<ClusterId, Vec<(AssetId, RegionId)>> = BTreeMap::new();

    for asset in state.active_assets() {
        for reg in &asset.metadata.face_regions {
            if matches!(reg.provenance, TagProvenance::Rejected { .. }) {
                continue;
            }
            match &reg.subject {
                RegionSubject::Named(pid) => {
                    *person_regions.entry(pid.clone()).or_insert(0) += 1;
                    if let Some(ref dn) = reg.display_name {
                        person_names
                            .entry(pid.clone())
                            .or_insert_with(|| dn.clone());
                    }
                    let list = person_assets.entry(pid.clone()).or_default();
                    if list.last() != Some(&asset.id) {
                        list.push(asset.id);
                    }
                }
                RegionSubject::Cluster(cid) => {
                    cluster_refs
                        .entry(cid.clone())
                        .or_default()
                        .push((asset.id, reg.id.clone()));
                }
                RegionSubject::Unassigned => {}
            }
        }
    }

    let mut seen_pids = std::collections::BTreeSet::new();
    let mut people: Vec<PersonSummary> = state
        .active_people()
        .into_iter()
        .map(|person| {
            seen_pids.insert(person.id.clone());
            let region_count = person_regions.get(&person.id).copied().unwrap_or(0);
            let asset_count = person_assets.get(&person.id).map_or(0, Vec::len);
            PersonSummary {
                person,
                region_count,
                asset_count,
            }
        })
        .collect();

    for (pid, region_count) in &person_regions {
        if seen_pids.contains(pid) {
            continue;
        }
        let asset_count = person_assets.get(pid).map_or(0, Vec::len);
        let display_name = person_names
            .get(pid)
            .cloned()
            .unwrap_or_else(|| pid.as_str().to_owned());
        people.push(PersonSummary {
            person: PersonRecord {
                id: pid.clone(),
                display_name,
                cover_region: None,
                alias_of: None,
                hidden: false,
            },
            region_count: *region_count,
            asset_count,
        });
    }
    people.sort_by(|a, b| a.person.id.cmp(&b.person.id));

    let mut clusters: Vec<PeopleClusterSummary> = cluster_refs
        .into_iter()
        .map(|(cluster_id, region_refs)| {
            let mut asset_ids: Vec<AssetId> = region_refs.iter().map(|(a, _)| *a).collect();
            asset_ids.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            asset_ids.dedup();
            let hidden = state.is_cluster_hidden(&cluster_id);
            PeopleClusterSummary {
                cluster_id,
                region_count: region_refs.len(),
                asset_ids,
                region_refs,
                hidden,
            }
        })
        .collect();

    clusters.sort_by(|a, b| {
        b.region_count
            .cmp(&a.region_count)
            .then_with(|| a.cluster_id.cmp(&b.cluster_id))
    });

    PeopleOverview { people, clusters }
}

/// Emits and applies an `UpsertFaceRegion` CRDT event.
pub fn upsert_face_region(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    asset_id: AssetId,
    region: FaceRegion,
) -> Result<CatalogEvent> {
    let ev = CatalogEvent::new(
        clock.tick(now_ms),
        CatalogOp::UpsertFaceRegion { asset_id, region },
    )?;
    state.apply_event(&ev)?;
    Ok(ev)
}

/// Emits and applies an `AssignRegionPerson` CRDT event (`Human` precedence).
pub fn assign_region_person(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    asset_id: AssetId,
    region_id: RegionId,
    person_id: PersonId,
) -> Result<CatalogEvent> {
    let ev = CatalogEvent::new(
        clock.tick(now_ms),
        CatalogOp::AssignRegionPerson {
            asset_id,
            region_id,
            person_id,
        },
    )?;
    state.apply_event(&ev)?;
    Ok(ev)
}

/// Emits and applies a `RejectRegion` CRDT event (`NotAFace`, `IgnoredCluster`, or `WrongPerson`).
pub fn reject_region(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    asset_id: AssetId,
    region_id: RegionId,
    reason: RejectReason,
) -> Result<CatalogEvent> {
    let ev = CatalogEvent::new(
        clock.tick(now_ms),
        CatalogOp::RejectRegion {
            asset_id,
            region_id,
            reason,
        },
    )?;
    state.apply_event(&ev)?;
    Ok(ev)
}

/// Names an automatic face cluster and promotes its regions to `Human` `Named(person_id)`.
pub fn name_cluster(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    cluster_id: ClusterId,
    display_name: impl Into<String>,
    person_id: Option<PersonId>,
) -> Result<CatalogEvent> {
    let name = display_name.into();
    let pid = person_id.unwrap_or_else(|| PersonId::from_seed(&name));
    let mut region_refs = Vec::new();
    for asset in state.active_assets() {
        for reg in &asset.metadata.face_regions {
            if matches!(reg.subject, RegionSubject::Cluster(ref cid) if cid == &cluster_id) {
                region_refs.push((asset.id, reg.id.clone()));
            }
        }
    }
    let ev = CatalogEvent::new(
        clock.tick(now_ms),
        CatalogOp::NameCluster {
            cluster_id,
            person_id: pid,
            display_name: name,
            region_refs,
        },
    )?;
    state.apply_event(&ev)?;
    Ok(ev)
}

/// Merges `source_id` into `target_id` across checkouts (`MergePersons`).
pub fn merge_persons(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    source_id: PersonId,
    target_id: PersonId,
) -> Result<CatalogEvent> {
    let ev = CatalogEvent::new(
        clock.tick(now_ms),
        CatalogOp::MergePersons {
            source_id,
            target_id,
        },
    )?;
    state.apply_event(&ev)?;
    Ok(ev)
}

/// Splits outlier face regions out to a newly created person (`SplitFacesToPerson`).
pub fn split_faces_to_person(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    splits: Vec<RegionSplit>,
    display_name: impl Into<String>,
    new_person_id: Option<PersonId>,
) -> Result<CatalogEvent> {
    let name = display_name.into();
    let pid = new_person_id.unwrap_or_else(|| PersonId::from_seed(&format!("{name}:{now_ms}")));
    let ev = CatalogEvent::new(
        clock.tick(now_ms),
        CatalogOp::SplitFacesToPerson {
            splits,
            new_person_id: pid,
            display_name: name,
        },
    )?;
    state.apply_event(&ev)?;
    Ok(ev)
}

/// Hides or unhides an unnamed cluster (`DismissCluster`).
pub fn dismiss_cluster(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    cluster_id: ClusterId,
    hidden: bool,
) -> Result<CatalogEvent> {
    let ev = CatalogEvent::new(
        clock.tick(now_ms),
        CatalogOp::DismissCluster { cluster_id, hidden },
    )?;
    state.apply_event(&ev)?;
    Ok(ev)
}

/// Projects resolved `FaceRegion`s from an [`crate::model::Asset`] into an [`XmpSidecar`]
/// ready for `mwg-rs:Regions` export.
pub fn sync_asset_regions_to_xmp(
    state: &CatalogState,
    asset_id: AssetId,
    oriented_dims: Option<(u32, u32)>,
) -> Option<XmpSidecar> {
    let asset = state.get_asset(asset_id)?;
    let mut xmp = XmpSidecar::from_asset(&asset);
    xmp.mwg_dimensions = oriented_dims;
    Some(xmp)
}
