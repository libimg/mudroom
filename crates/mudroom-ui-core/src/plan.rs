use chrono::NaiveDate;
use mudroom_core::{
    CaptureMeta, EndpointUri, EntryMeta, PathTransform, PathTransformConfig, PlannedDest,
    SkipReason, TransferMode, TransferPlan,
};
use serde::{Deserialize, Serialize};

/// Action badge for a row in the live plan preview table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanRowAction {
    Transfer,
    IgnoredByGlob,
    AlreadyCompleted,
}

impl PlanRowAction {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Transfer => "Transfer",
            Self::IgnoredByGlob => "Ignored",
            Self::AlreadyCompleted => "Skipped (Seen)",
        }
    }
}

/// Single resolved row in the live plan preview table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRow {
    pub source_key: String,
    pub size_bytes: Option<u64>,
    pub sequence: Option<u64>,
    pub resolved_dests: Vec<PlannedDest>,
    pub action: PlanRowAction,
    pub hash_pending: bool,
}

/// Complete live plan preview computed at 0 ms from `mudroom-core::PathTransform`
/// or hydrated from a remote/local [`TransferPlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanPreview {
    pub rows: Vec<PlanRow>,
    pub planned_count: usize,
    pub ignored_count: usize,
    pub already_completed_count: usize,
    pub total_known_bytes: u64,
    pub error: Option<String>,
}

/// Deterministic photography sample entries used for immediate 0 ms live template
/// previews (especially in browser/PWA mode before scanning a real source).
pub fn sample_entries() -> Vec<(EntryMeta, Option<CaptureMeta>)> {
    let date = NaiveDate::from_ymd_opt(2026, 12, 29);
    let eos = Some(CaptureMeta {
        camera_make: Some("Canon".into()),
        camera_model: Some("EOS R5".into()),
        capture_time: Some("2026:12:29 18:42:10".into()),
        date,
    });
    vec![
        (
            EntryMeta {
                key: "DCIM/100EOSR5/IMG_4821.CR3".into(),
                size_bytes: Some(46_200_000),
                ..Default::default()
            },
            eos.clone(),
        ),
        (
            EntryMeta {
                key: "DCIM/100EOSR5/IMG_4820.CR3".into(),
                size_bytes: Some(44_800_000),
                ..Default::default()
            },
            eos.clone(),
        ),
        (
            EntryMeta {
                key: "DCIM/100EOSR5/IMG_4822.JPG".into(),
                size_bytes: Some(11_400_000),
                ..Default::default()
            },
            eos,
        ),
        (
            EntryMeta {
                key: "DCIM/100EOSR5/IMG_4821.THM".into(),
                size_bytes: Some(18_432),
                ..Default::default()
            },
            None,
        ),
    ]
}

/// Computes a 0 ms pure-Rust [`PlanPreview`] via [`PathTransform::plan_batch`].
pub fn build_plan_preview(
    source_raw: &str,
    dests_raw: &[String],
    mode: TransferMode,
    tx_cfg: &PathTransformConfig,
    entries: &[(EntryMeta, Option<CaptureMeta>)],
) -> PlanPreview {
    let source = match EndpointUri::parse(source_raw.trim()) {
        Ok(u) => u,
        Err(e) => {
            return PlanPreview {
                error: Some(format!("source: {e}")),
                ..Default::default()
            };
        }
    };

    let mut dests = Vec::with_capacity(dests_raw.len());
    for (idx, raw) in dests_raw.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        match EndpointUri::parse(t) {
            Ok(u) => dests.push(u),
            Err(e) => {
                return PlanPreview {
                    error: Some(format!("dest {}: {e}", idx + 1)),
                    ..Default::default()
                };
            }
        }
    }
    if dests.is_empty() {
        return PlanPreview {
            error: Some("add at least one destination URI".into()),
            ..Default::default()
        };
    }

    let tx = match PathTransform::compile(tx_cfg.clone()) {
        Ok(tx) => tx,
        Err(e) => {
            return PlanPreview {
                error: Some(e.to_string()),
                ..Default::default()
            };
        }
    };

    match tx.plan_batch(source, &dests, mode, entries) {
        Ok(plan) => from_transfer_plan(&plan),
        Err(e) => PlanPreview {
            error: Some(e.to_string()),
            ..Default::default()
        },
    }
}

/// Converts a [`TransferPlan`] returned by `mudroom-core`/`mudroom-transport`
/// into a [`PlanPreview`] sorted consistently for UI rendering.
pub fn from_transfer_plan(plan: &TransferPlan) -> PlanPreview {
    let mut rows = Vec::with_capacity(plan.items.len() + plan.skipped.len());
    for item in &plan.items {
        let hash_pending = item.destinations.iter().any(|d| d.hash_pending);
        rows.push(PlanRow {
            source_key: item.source_entry.key.clone(),
            size_bytes: item.source_entry.size_bytes,
            sequence: Some(item.sequence),
            resolved_dests: item.destinations.clone(),
            action: PlanRowAction::Transfer,
            hash_pending,
        });
    }
    let mut ignored_count = 0usize;
    let mut already_completed_count = 0usize;
    for sk in &plan.skipped {
        let action = match sk.reason {
            SkipReason::IgnoredByGlob => {
                ignored_count += 1;
                PlanRowAction::IgnoredByGlob
            }
            SkipReason::AlreadyCompleted => {
                already_completed_count += 1;
                PlanRowAction::AlreadyCompleted
            }
        };
        rows.push(PlanRow {
            source_key: sk.key.clone(),
            size_bytes: None,
            sequence: None,
            resolved_dests: Vec::new(),
            action,
            hash_pending: false,
        });
    }
    rows.sort_by(|a, b| a.source_key.cmp(&b.source_key));
    PlanPreview {
        planned_count: plan.items.len(),
        ignored_count,
        already_completed_count,
        total_known_bytes: plan.total_known_bytes,
        rows,
        error: None,
    }
}
