//! Bulk non-destructive editing CLI (`mud edit {apply, match-look, apply-style, auto-level, crop, variants, undo-batch, triage, export}`)
//! implementing `specs/edit.md` §5.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use libimg_core::ResourceBudget;
use mudroom_catalog::{
    AutoOp, BATCH_PROGRESS_SCHEMA, BatchExecOptions, BatchId, BatchProgressEvent,
    CanonicalCatalogSnapshot, CatalogCheckout, CatalogEvent, CatalogOp, CatalogState,
    ConflictPolicy, CropRect, CurvePoint, EditPatch, EditPlan, EditSelector, HlcClock,
    LibraryStore, PatchValue, ScalarOp, StyleProfileRef, Variant, VariantId, commit_edit_plan,
    decode_path_to_linear, extract_look_profile_from_path, fit_style_from_file_pairs,
    hash_blake3_hex, parse_cube_lut_str, parse_style_profile_str, plan_edit_patch, plan_match_look,
    render_contact_sheet_png, resolve_library_path, resolve_local_asset_path, select_edit_targets,
    serialize_style_profile_toml, undo_batch,
};
use mudroom_core::{AssetId, ResourcePreset};
use serde::Serialize;

use crate::{
    config::load_cfg,
    emit,
    style::{self, Theme},
};

const EDIT_EXAMPLES: &str = "\
Examples:
  mud edit apply --query \"tag:Wedding|Ceremony\" --ev-rel +0.35 --contrast-rel +10 --dry-run
  mud edit match-look --from-hero ./hero.dng --query \"tag:Reception\" --smooth-bursts
  mud edit apply-style --style ./film.toml --query \"flag:pick\" --strength 0.85
  mud edit auto-level --query \"tag:Inbox\" --auto-wb --yes
  mud edit crop --assets <ASSET_ID> --auto-crop --aspect 3:2
  mud edit undo-batch <BATCH_ID> --on-conflict abort";

#[derive(Args)]
#[command(after_help = EDIT_EXAMPLES)]
pub(crate) struct EditArgs {
    /// Stream newline-delimited JSON records to stdout.
    #[arg(long, global = true)]
    pub ndjson: bool,
    #[command(subcommand)]
    pub cmd: EditCmd,
}

#[derive(Subcommand)]
pub(crate) enum EditCmd {
    /// Apply absolute or relative tone, white balance, color, or reset patches across matched assets.
    Apply(Box<ApplyEditArgs>),
    /// Match exposure, white balance, and tone across bursts to a hero photo's LookProfile.
    MatchLook(MatchLookArgs),
    /// Fit or apply a 6-stage StyleProfile / .cube LUT across matched assets.
    ApplyStyle(ApplyStyleArgs),
    /// Run content-aware percentile auto-level (and optional gray-world auto-WB) across matched assets.
    AutoLevel(AutoLevelArgs),
    /// Apply explicit crop, straightening, auto-horizon, or inscribed auto-crop across matched assets.
    Crop(CropEditArgs),
    /// List, fork, delete, or promote virtual-copy variants on matched assets.
    Variants(VariantsArgs),
    /// Atomically revert a bulk edit batch by batch_id using compensating CRDT events.
    UndoBatch(UndoBatchArgs),
    /// Inspect outlier / clamped items recorded by a bulk edit batch.
    Triage(TriageArgs),
    /// Render and export edited assets to JPEG, PNG, or TIFF using the catalog publish pipeline.
    Export(Box<crate::catalog::PublishArgs>),
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum PresetArg {
    Quiet,
    #[default]
    Balanced,
    Ludicrous,
}

impl From<PresetArg> for ResourcePreset {
    fn from(v: PresetArg) -> Self {
        match v {
            PresetArg::Quiet => Self::Quiet,
            PresetArg::Balanced => Self::Balanced,
            PresetArg::Ludicrous => Self::Ludicrous,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum ConflictPolicyArg {
    #[default]
    Abort,
    Skip,
    Force,
}

impl From<ConflictPolicyArg> for ConflictPolicy {
    fn from(v: ConflictPolicyArg) -> Self {
        match v {
            ConflictPolicyArg::Abort => Self::Abort,
            ConflictPolicyArg::Skip => Self::Skip,
            ConflictPolicyArg::Force => Self::Force,
        }
    }
}

#[derive(Args, Clone, Default)]
pub(crate) struct TargetArgs {
    /// Target catalog checkout directory, SQLite Library (.db), or .mudroom.cat.json (defaults to local SQLite Library).
    #[arg(long)]
    pub catalog: Option<PathBuf>,
    /// Unified Search DSL query selecting target assets.
    #[arg(long)]
    pub query: Option<String>,
    /// Explicit comma-separated asset IDs.
    #[arg(long, value_delimiter = ',')]
    pub assets: Vec<String>,
    /// Collection ID or name selecting target assets.
    #[arg(long)]
    pub collection: Option<String>,
    /// Target variant ID (or '*' for all variants on each matched asset).
    #[arg(long, default_value = "master")]
    pub variant: String,
    /// Fork target variant from this existing variant when missing (e.g. 'master').
    #[arg(long)]
    pub fork_from: Option<String>,
    /// Preview planned per-asset changes without writing CRDT events.
    #[arg(long)]
    pub dry_run: bool,
    /// Skip interactive/large-batch confirmation.
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Include diagnostic explain lines in output.
    #[arg(long)]
    pub explain: bool,
    /// Worker concurrency preset.
    #[arg(long, value_enum, default_value = "balanced")]
    pub preset: PresetArg,
    /// Explicit bounded worker thread count (1..=64).
    #[arg(long)]
    pub threads: Option<usize>,
    /// Additional local search roots for locating RAW/proxy media files.
    #[arg(long = "search-root")]
    pub search_roots: Vec<PathBuf>,
    /// Burst/scene clustering time gap threshold in seconds.
    #[arg(long, default_value_t = 120)]
    pub cluster_gap_secs: i64,
    /// Render a PNG contact sheet of planned/edited targets at this path.
    #[arg(long)]
    pub contact_sheet: Option<PathBuf>,
    /// Stream per-item NDJSON progress events to stderr.
    #[arg(long)]
    pub progress: bool,
}

impl TargetArgs {
    fn selector(&self) -> Result<EditSelector> {
        if let Some(ref q) = self.query {
            return Ok(EditSelector::Query(q.clone()));
        }
        if !self.assets.is_empty() {
            let mut ids = Vec::with_capacity(self.assets.len());
            for raw in &self.assets {
                ids.push(
                    AssetId::from_hex(raw.trim())
                        .with_context(|| format!("invalid asset ID '{raw}'"))?,
                );
            }
            return Ok(EditSelector::Assets(ids));
        }
        if let Some(ref c) = self.collection {
            return Ok(EditSelector::Collection(c.clone()));
        }
        Ok(EditSelector::All)
    }

    fn fork_variant(&self) -> Result<Option<VariantId>> {
        self.fork_from
            .as_deref()
            .map(VariantId::parse)
            .transpose()
            .map_err(Into::into)
    }

    fn exec_options(&self, default_root: Option<&Path>) -> BatchExecOptions {
        let mut roots = self.search_roots.clone();
        if let Some(r) = default_root {
            roots.push(r.to_path_buf());
        }
        BatchExecOptions {
            preset: self.preset.into(),
            threads: self.threads,
            budget: ResourceBudget::default(),
            cluster_gap_secs: self.cluster_gap_secs,
            fg_active: None,
            search_roots: roots,
        }
    }
}

#[derive(Args, Clone, Default)]
pub(crate) struct ApplyEditArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Absolute exposure compensation in EV (-8.0..=8.0).
    #[arg(long, allow_hyphen_values = true)]
    pub ev: Option<f64>,
    /// Relative exposure compensation delta in EV.
    #[arg(long, allow_hyphen_values = true)]
    pub ev_rel: Option<f64>,
    /// Absolute white balance temperature in Kelvin (1800..=50000).
    #[arg(long, allow_hyphen_values = true)]
    pub wb_temp: Option<f64>,
    /// Relative white balance temperature delta.
    #[arg(long, allow_hyphen_values = true)]
    pub wb_temp_rel: Option<f64>,
    /// Multiplicative white balance temperature scale.
    #[arg(long)]
    pub wb_temp_scale: Option<f64>,
    /// Absolute green-magenta tint (-150..=150).
    #[arg(long, allow_hyphen_values = true)]
    pub wb_tint: Option<f64>,
    /// Relative tint delta.
    #[arg(long, allow_hyphen_values = true)]
    pub wb_tint_rel: Option<f64>,
    /// Absolute contrast (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub contrast: Option<f64>,
    /// Relative contrast delta.
    #[arg(long, allow_hyphen_values = true)]
    pub contrast_rel: Option<f64>,
    /// Absolute highlights (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub highlights: Option<f64>,
    /// Relative highlights delta.
    #[arg(long, allow_hyphen_values = true)]
    pub highlights_rel: Option<f64>,
    /// Absolute shadows (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub shadows: Option<f64>,
    /// Relative shadows delta.
    #[arg(long, allow_hyphen_values = true)]
    pub shadows_rel: Option<f64>,
    /// Absolute whites (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub whites: Option<f64>,
    /// Relative whites delta.
    #[arg(long, allow_hyphen_values = true)]
    pub whites_rel: Option<f64>,
    /// Absolute blacks (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub blacks: Option<f64>,
    /// Relative blacks delta.
    #[arg(long, allow_hyphen_values = true)]
    pub blacks_rel: Option<f64>,
    /// Absolute clarity (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub clarity: Option<f64>,
    /// Relative clarity delta.
    #[arg(long, allow_hyphen_values = true)]
    pub clarity_rel: Option<f64>,
    /// Absolute vibrance (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub vibrance: Option<f64>,
    /// Relative vibrance delta.
    #[arg(long, allow_hyphen_values = true)]
    pub vibrance_rel: Option<f64>,
    /// Absolute saturation (-100..=100).
    #[arg(long, allow_hyphen_values = true)]
    pub saturation: Option<f64>,
    /// Relative saturation delta.
    #[arg(long, allow_hyphen_values = true)]
    pub saturation_rel: Option<f64>,
    /// Absolute straighten rotation degrees (-45..=45).
    #[arg(long, allow_hyphen_values = true)]
    pub rotate: Option<f64>,
    /// Relative rotation delta in degrees.
    #[arg(long, allow_hyphen_values = true)]
    pub rotate_rel: Option<f64>,
    /// Parametric tone curve control points (`x0:y0,x1:y1,...` with normalized `0.0..=1.0` coordinates).
    #[arg(long, value_name = "X:Y,...")]
    pub tone_curve: Option<String>,
    /// Clear all edit adjustments back to neutral.
    #[arg(long)]
    pub reset_all: bool,
}

#[derive(Args, Clone)]
pub(crate) struct MatchLookArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Hero asset ID or local image path whose LookProfile is extracted as target.
    #[arg(long)]
    pub from_hero: Option<String>,
    /// Path to a pre-extracted LookProfile JSON file.
    #[arg(long)]
    pub profile: Option<PathBuf>,
    /// LookProfile identifier recorded on matched variants.
    #[arg(long, default_value = "hero-look")]
    pub look_id: String,
    /// Optional .cube LUT path applied alongside LookProfile solving.
    #[arg(long)]
    pub lut: Option<PathBuf>,
    /// Apply bilateral temporal smoothing across burst clusters.
    #[arg(long)]
    pub smooth_bursts: bool,
}

#[derive(Args, Clone)]
pub(crate) struct ApplyStyleArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Path to a StyleProfile TOML or JSON file.
    #[arg(long)]
    pub style: Option<PathBuf>,
    /// Fit a StyleProfile from comma-separated 'raw_path:target_path' pairs.
    #[arg(long, value_delimiter = ',')]
    pub fit_pairs: Vec<String>,
    /// Optional output path when saving a fitted StyleProfile TOML.
    #[arg(long)]
    pub save_style: Option<PathBuf>,
    /// StyleProfile identifier stored in EditDelta.extra["mudroom.style_v1"].
    #[arg(long, default_value = "custom-style")]
    pub style_id: String,
    /// Style blend strength in 0.0..=1.0.
    #[arg(long, default_value_t = 1.0)]
    pub strength: f64,
    /// Adaptive mode ('static', 'highlights-only', 'scene-adaptive').
    #[arg(long, default_value = "static")]
    pub adaptive_mode: String,
    /// Optional .cube LUT path stored in EditDelta.extra["mudroom.lut_v1"].
    #[arg(long)]
    pub lut: Option<PathBuf>,
    /// LUT blend intensity in 0.0..=1.0.
    #[arg(long, default_value_t = 1.0)]
    pub lut_intensity: f64,
}

#[derive(Args, Clone)]
pub(crate) struct AutoLevelArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Maximum highlight clipping percentage target (default 0.5).
    #[arg(long, default_value_t = 0.5)]
    pub target_clip_pct: f64,
    /// Also run gray-world automatic white balance.
    #[arg(long)]
    pub auto_wb: bool,
}

#[derive(Args, Clone)]
pub(crate) struct CropEditArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Explicit normalized crop rectangle 'left,top,right,bottom'.
    #[arg(long)]
    pub rect: Option<String>,
    /// Explicit rotation degrees (-45..=45).
    #[arg(long, allow_hyphen_values = true)]
    pub rotate: Option<f64>,
    /// Clamp horizon straightening angle.
    #[arg(long)]
    pub auto_horizon: bool,
    /// Compute inscribed auto-crop rectangle.
    #[arg(long)]
    pub auto_crop: bool,
    /// Target aspect ratio 'W:H' (e.g. '3:2' or '16:9').
    #[arg(long)]
    pub aspect: Option<String>,
    /// Clear crop & rotation back to uncropped.
    #[arg(long)]
    pub clear: bool,
}

#[derive(Args, Clone)]
pub(crate) struct VariantsArgs {
    #[command(subcommand)]
    pub cmd: VariantsCmd,
}

#[derive(Subcommand, Clone)]
pub(crate) enum VariantsCmd {
    /// List variants on matched assets.
    List(TargetArgs),
    /// Fork a new virtual copy on matched assets.
    Fork {
        #[command(flatten)]
        target: TargetArgs,
        /// New virtual copy variant ID.
        new_variant: String,
        /// Optional human label for the virtual copy.
        #[arg(long)]
        name: Option<String>,
    },
    /// Delete a non-master virtual copy on matched assets.
    Delete {
        #[command(flatten)]
        target: TargetArgs,
        /// Variant ID to remove (cannot remove 'master').
        variant_id: String,
    },
    /// Copy a virtual copy's recipe onto 'master'.
    Promote {
        #[command(flatten)]
        target: TargetArgs,
        /// Source virtual copy variant ID to promote into 'master'.
        from_variant: String,
    },
}

#[derive(Args, Clone)]
pub(crate) struct UndoBatchArgs {
    /// Batch ID to revert.
    pub batch_id: String,
    /// Target catalog checkout directory, SQLite Library (.db), or .mudroom.cat.json.
    #[arg(long)]
    pub catalog: Option<PathBuf>,
    /// Conflict resolution policy if touched variants were modified later.
    #[arg(long, value_enum, default_value = "abort")]
    pub on_conflict: ConflictPolicyArg,
    /// Preview undo without writing compensating events.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Clone)]
pub(crate) struct TriageArgs {
    /// Batch ID to inspect.
    pub batch_id: String,
    /// Target catalog checkout directory, SQLite Library (.db), or .mudroom.cat.json.
    #[arg(long)]
    pub catalog: Option<PathBuf>,
}

pub(crate) enum CatalogTarget {
    Checkout(CatalogCheckout),
    Library(LibraryStore),
    CanonicalFile(PathBuf, Box<CanonicalCatalogSnapshot>),
}

impl CatalogTarget {
    pub fn open_existing(path_opt: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        let cfg = load_cfg(&crate::config::ConfigArgs::default())?;
        let path = match path_opt {
            Some(p) => p.to_path_buf(),
            None => resolve_library_path(None, Some(&cfg.config)),
        };
        if path.is_dir() {
            let checkout = CatalogCheckout::open(&path, None)
                .with_context(|| format!("open catalog checkout {}", path.display()))?;
            let root = Some(path);
            return Ok((Self::Checkout(checkout), root));
        }
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            let snap = CanonicalCatalogSnapshot::read_from_file(&path)
                .with_context(|| format!("read canonical catalog {}", path.display()))?;
            let root = path.parent().map(Path::to_path_buf);
            return Ok((Self::CanonicalFile(path, Box::new(snap)), root));
        }
        let lib = LibraryStore::open_existing(&path)
            .with_context(|| format!("open SQLite Library {}", path.display()))?;
        let root = path.parent().map(Path::to_path_buf);
        Ok((Self::Library(lib), root))
    }

    pub fn open(path_opt: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        Self::open_existing(path_opt)
    }

    pub fn load_state_and_events(&self) -> Result<(CatalogState, Vec<CatalogEvent>)> {
        match self {
            Self::Checkout(c) => c.load_canonical_state().map_err(Into::into),
            Self::Library(l) => {
                let state = l.load_state()?;
                let events = l.pull_events_since(&BTreeMap::new())?;
                Ok((state, events))
            }
            Self::CanonicalFile(_, snap) => Ok((snap.state.clone(), Vec::new())),
        }
    }

    pub fn new_clock(&self, state: &CatalogState, now_ms: i64) -> Result<HlcClock> {
        match self {
            Self::Checkout(c) => {
                let actor = c.manifest().actor_id.clone();
                let mut clock = HlcClock::new(actor.clone(), now_ms);
                if let Some(wm) = state.actor_watermarks.get(&actor) {
                    clock.receive(now_ms, wm);
                }
                Ok(clock)
            }
            Self::Library(l) => {
                let (mut clock, _) = l.next_clock()?;
                let actor = clock.last().actor_id.clone();
                if let Some(wm) = state.actor_watermarks.get(&actor) {
                    clock.receive(now_ms, wm);
                }
                Ok(clock)
            }
            Self::CanonicalFile(_, _) => {
                let actor = mudroom_catalog::ActorId::parse("cli-edit").expect("static actor");
                let mut clock = HlcClock::new(actor.clone(), now_ms);
                if let Some(wm) = state.actor_watermarks.get(&actor) {
                    clock.receive(now_ms, wm);
                }
                Ok(clock)
            }
        }
    }

    pub fn commit_events(
        &mut self,
        events: &[CatalogEvent],
        next_state: &CatalogState,
    ) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        match self {
            Self::Checkout(c) => {
                c.record_local_events(events)?;
            }
            Self::Library(l) => {
                l.append_events(events)?;
            }
            Self::CanonicalFile(path, snap) => {
                let updated =
                    CanonicalCatalogSnapshot::new(next_state.clone(), snap.exported_at.clone())?;
                updated.write_to_file(path)?;
                **snap = updated;
            }
        }
        Ok(())
    }
}

pub(crate) fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn scalar_from_pair(
    abs: Option<f64>,
    rel: Option<f64>,
    scale: Option<f64>,
) -> Result<Option<ScalarOp>> {
    let count =
        usize::from(abs.is_some()) + usize::from(rel.is_some()) + usize::from(scale.is_some());
    if count > 1 {
        bail!("cannot combine absolute, relative (*-rel), and scale flags on the same field");
    }
    Ok(abs
        .map(ScalarOp::Set)
        .or_else(|| rel.map(ScalarOp::Add))
        .or_else(|| scale.map(ScalarOp::Scale)))
}

fn emit_progress_lines(plan: &EditPlan, batch_id: &str) {
    let total = plan.items.len();
    for (idx, item) in plan.items.iter().enumerate() {
        let ev = BatchProgressEvent {
            schema: BATCH_PROGRESS_SCHEMA.to_owned(),
            batch_id: batch_id.to_owned(),
            done: idx + 1,
            total,
            asset_id: item.asset_id,
            variant_id: item.variant_id.clone(),
            cluster_id: item.cluster_id.clone(),
            status: item.solve_status.clone(),
        };
        if let Ok(line) = serde_json::to_string(&ev) {
            eprintln!("{line}");
        }
    }
}

fn maybe_write_contact_sheet(
    sheet_path: Option<&Path>,
    state: &CatalogState,
    plan: &EditPlan,
    exec_opts: &BatchExecOptions,
) -> Result<Option<PathBuf>> {
    let Some(out_path) = sheet_path else {
        return Ok(None);
    };
    let mut frames = Vec::new();
    for item in plan.items.iter().take(64) {
        if let Some(asset) = state.get_asset(item.asset_id)
            && let Some(p) = resolve_local_asset_path(&asset, &exec_opts.search_roots)
            && let Ok(mut frame) = decode_path_to_linear(&p, &exec_opts.budget, true)
        {
            let _ = mudroom_catalog::apply_mudroom_edit_to_frame(
                &mut frame,
                &item.after,
                None,
                None,
                &exec_opts.budget,
            );
            frames.push(frame);
        }
    }
    if frames.is_empty() {
        bail!("cannot render contact sheet: no local source files found for matched targets");
    }
    let png = render_contact_sheet_png(&frames, 4, 256, &exec_opts.budget)?;
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, png)?;
    Ok(Some(out_path.to_path_buf()))
}

fn emit_ndjson_line<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn finalize_edit_plan(
    target_args: &TargetArgs,
    mut catalog: CatalogTarget,
    mut state: CatalogState,
    mut plan: EditPlan,
    exec_opts: &BatchExecOptions,
    json: bool,
    ndjson: bool,
) -> Result<()> {
    if !target_args.explain {
        plan.explain.clear();
    }
    if target_args.dry_run {
        if target_args.progress {
            emit_progress_lines(&plan, "dry-run");
        }
        if ndjson {
            for item in &plan.items {
                emit_ndjson_line(item)?;
            }
            return emit_ndjson_line(&serde_json::json!({
                "kind": "summary",
                "schema": plan.schema,
                "command": plan.command,
                "dry_run": true,
                "matched_assets": plan.matched_assets,
                "summary": plan.summary,
            }));
        }
        emit(json, &plan, || {
            let t = Theme::stdout();
            println!(
                "{} {} matched, {} would update, {} unchanged ({} clusters)",
                t.accent("dry-run:"),
                plan.matched_assets,
                plan.summary.would_update,
                plan.summary.unchanged,
                plan.clusters.len()
            );
        })?;
        return Ok(());
    }

    if plan.summary.would_update > 100 && !target_args.yes && !style::is_agent() {
        bail!(
            "refusing to edit {} variants without --yes (pass --dry-run to preview)",
            plan.summary.would_update
        );
    }

    let now_ms = now_utc_ms();
    let mut clock = catalog.new_clock(&state, now_ms)?;
    let (events, mut report) = commit_edit_plan(
        &mut state,
        &mut clock,
        now_ms,
        &plan,
        target_args.query.clone(),
    )?;
    catalog.commit_events(&events, &state)?;
    if target_args.progress {
        emit_progress_lines(&plan, report.batch_id.as_str());
    }
    if let Some(sheet) = maybe_write_contact_sheet(
        target_args.contact_sheet.as_deref(),
        &state,
        &plan,
        exec_opts,
    )? {
        report.contact_sheets.push(sheet);
    }
    if ndjson {
        for item in &plan.items {
            emit_ndjson_line(item)?;
        }
        return emit_ndjson_line(&report);
    }
    emit(json, &report, || {
        let t = Theme::stdout();
        println!(
            "{} batch={} updated={} unchanged={} clamped={} outliers={}",
            t.ok("committed"),
            report.batch_id,
            report.updated,
            report.unchanged,
            report.clamped,
            report.outliers.len()
        );
    })
}

pub(crate) fn cmd_edit(args: EditArgs, json: bool) -> Result<()> {
    let ndjson = args.ndjson;
    match args.cmd {
        EditCmd::Apply(a) => cmd_edit_apply(*a, json, ndjson),
        EditCmd::MatchLook(a) => cmd_edit_match_look(a, json, ndjson),
        EditCmd::ApplyStyle(a) => cmd_edit_apply_style(a, json, ndjson),
        EditCmd::AutoLevel(a) => cmd_edit_auto_level(a, json, ndjson),
        EditCmd::Crop(a) => cmd_edit_crop(a, json, ndjson),
        EditCmd::Variants(a) => cmd_edit_variants(a, json, ndjson),
        EditCmd::UndoBatch(a) => cmd_edit_undo_batch(a, json, ndjson),
        EditCmd::Triage(a) => cmd_edit_triage(a, json, ndjson),
        EditCmd::Export(a) => crate::catalog::cmd_publish(*a, json),
    }
}

fn parse_tone_curve_arg(raw: &str) -> Result<Vec<CurvePoint>> {
    let mut pts: Vec<CurvePoint> = Vec::new();
    for seg in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (xs, ys) = seg
            .split_once(':')
            .ok_or_else(|| anyhow!("invalid --tone-curve point '{seg}' (expected 'x:y')"))?;
        let x: f64 = xs
            .trim()
            .parse()
            .with_context(|| format!("invalid --tone-curve x '{xs}'"))?;
        let y: f64 = ys
            .trim()
            .parse()
            .with_context(|| format!("invalid --tone-curve y '{ys}'"))?;
        if !x.is_finite()
            || !y.is_finite()
            || !(0.0..=1.0).contains(&x)
            || !(0.0..=1.0).contains(&y)
        {
            bail!("--tone-curve coordinates must be finite values in 0.0..=1.0 (got {x}:{y})");
        }
        if let Some(prev) = pts.last()
            && x < prev.x
        {
            bail!(
                "--tone-curve x coordinates must be non-decreasing ({x} < {})",
                prev.x
            );
        }
        pts.push(CurvePoint { x, y });
    }
    if pts.len() < 2 {
        bail!("--tone-curve requires at least 2 points (e.g. '0:0,0.25:0.35,0.75:0.80,1:1')");
    }
    Ok(pts)
}

fn cmd_edit_apply(a: ApplyEditArgs, json: bool, ndjson: bool) -> Result<()> {
    let patch = if a.reset_all {
        EditPatch {
            ev: Some(ScalarOp::Clear),
            wb_temp_k: Some(ScalarOp::Clear),
            wb_tint: Some(ScalarOp::Clear),
            contrast: Some(ScalarOp::Clear),
            highlights: Some(ScalarOp::Clear),
            shadows: Some(ScalarOp::Clear),
            whites: Some(ScalarOp::Clear),
            blacks: Some(ScalarOp::Clear),
            clarity: Some(ScalarOp::Clear),
            vibrance: Some(ScalarOp::Clear),
            saturation: Some(ScalarOp::Clear),
            rotation_deg: Some(ScalarOp::Clear),
            crop: Some(PatchValue::Clear),
            tone_curve: Some(PatchValue::Clear),
            look_profile_id: Some(PatchValue::Clear),
            style_profile_ref: Some(PatchValue::Clear),
            lut_ref: Some(PatchValue::Clear),
            ..Default::default()
        }
    } else {
        let tone_curve = a
            .tone_curve
            .as_deref()
            .map(parse_tone_curve_arg)
            .transpose()?
            .map(PatchValue::Set);
        EditPatch {
            ev: scalar_from_pair(a.ev, a.ev_rel, None)?,
            wb_temp_k: scalar_from_pair(a.wb_temp, a.wb_temp_rel, a.wb_temp_scale)?,
            wb_tint: scalar_from_pair(a.wb_tint, a.wb_tint_rel, None)?,
            contrast: scalar_from_pair(a.contrast, a.contrast_rel, None)?,
            highlights: scalar_from_pair(a.highlights, a.highlights_rel, None)?,
            shadows: scalar_from_pair(a.shadows, a.shadows_rel, None)?,
            whites: scalar_from_pair(a.whites, a.whites_rel, None)?,
            blacks: scalar_from_pair(a.blacks, a.blacks_rel, None)?,
            clarity: scalar_from_pair(a.clarity, a.clarity_rel, None)?,
            vibrance: scalar_from_pair(a.vibrance, a.vibrance_rel, None)?,
            saturation: scalar_from_pair(a.saturation, a.saturation_rel, None)?,
            rotation_deg: scalar_from_pair(a.rotate, a.rotate_rel, None)?,
            tone_curve,
            ..Default::default()
        }
    };

    let (catalog, root) = CatalogTarget::open_existing(a.target.catalog.as_deref())?;
    let (state, _) = catalog.load_state_and_events()?;
    let selector = a.target.selector()?;
    let fork_from = a.target.fork_variant()?;
    let exec_opts = a.target.exec_options(root.as_deref());
    let plan = plan_edit_patch(
        &state,
        &selector,
        &a.target.variant,
        fork_from.as_ref(),
        &patch,
        "mud edit apply",
        &exec_opts,
    )?;
    finalize_edit_plan(&a.target, catalog, state, plan, &exec_opts, json, ndjson)
}

fn cmd_edit_match_look(a: MatchLookArgs, json: bool, ndjson: bool) -> Result<()> {
    let (catalog, root) = CatalogTarget::open_existing(a.target.catalog.as_deref())?;
    let (state, _) = catalog.load_state_and_events()?;
    let exec_opts = a.target.exec_options(root.as_deref());

    let profile = if let Some(ref p) = a.profile {
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("read LookProfile {}", p.display()))?;
        serde_json::from_str(&raw).with_context(|| format!("parse LookProfile {}", p.display()))?
    } else if let Some(ref hero) = a.from_hero {
        let path_candidate = PathBuf::from(hero);
        let hero_path = if path_candidate.is_file() {
            path_candidate
        } else {
            let aid = AssetId::from_hex(hero).with_context(|| {
                format!("--from-hero '{hero}' is neither an existing file nor a valid asset ID")
            })?;
            let asset = state
                .get_asset(aid)
                .ok_or_else(|| anyhow!("hero asset '{aid}' not found in catalog"))?;
            resolve_local_asset_path(&asset, &exec_opts.search_roots)
                .ok_or_else(|| anyhow!("hero asset '{aid}' has no readable local file"))?
        };
        extract_look_profile_from_path(&hero_path, &exec_opts.budget)?
    } else {
        bail!("must supply either --from-hero <PATH|ASSET_ID> or --profile <JSON>");
    };

    let creative_lut = if let Some(ref lut_path) = a.lut {
        let raw = std::fs::read_to_string(lut_path)
            .with_context(|| format!("read LUT {}", lut_path.display()))?;
        Some(parse_cube_lut_str(&raw, &exec_opts.budget)?)
    } else {
        None
    };

    let match_opts = mudroom_catalog::MatchLookOptions {
        profile,
        look_profile_id: a.look_id,
        creative_lut,
        smooth_bursts: a.smooth_bursts,
        smooth_options: libimg_ops::TemporalSmoothOptions::default(),
    };

    let selector = a.target.selector()?;
    let fork_from = a.target.fork_variant()?;
    let plan = plan_match_look(
        &state,
        &selector,
        &a.target.variant,
        fork_from.as_ref(),
        &match_opts,
        "mud edit match-look",
        &exec_opts,
    )?;
    finalize_edit_plan(&a.target, catalog, state, plan, &exec_opts, json, ndjson)
}

fn cmd_edit_apply_style(a: ApplyStyleArgs, json: bool, ndjson: bool) -> Result<()> {
    let (catalog, root) = CatalogTarget::open_existing(a.target.catalog.as_deref())?;
    let (state, _) = catalog.load_state_and_events()?;
    let exec_opts = a.target.exec_options(root.as_deref());

    let mut blake3_hex = None;
    let mut style_id = a.style_id.clone();

    if !a.fit_pairs.is_empty() {
        let mut parsed_pairs = Vec::with_capacity(a.fit_pairs.len());
        for pair in &a.fit_pairs {
            let (raw_s, tgt_s) = pair.split_once(':').ok_or_else(|| {
                anyhow!("--fit-pairs item '{pair}' must be 'raw_path:target_path'")
            })?;
            parsed_pairs.push((PathBuf::from(raw_s), PathBuf::from(tgt_s)));
        }
        let (fitted, _) = fit_style_from_file_pairs(&parsed_pairs, &style_id, &exec_opts.budget)?;
        let toml_s = serialize_style_profile_toml(&fitted)?;
        blake3_hex = Some(hash_blake3_hex(toml_s.as_bytes()));
        if !a.target.dry_run
            && let Some(ref out_p) = a.save_style
        {
            std::fs::write(out_p, toml_s.as_bytes())?;
        }
    } else if let Some(ref style_path) = a.style {
        let raw = std::fs::read_to_string(style_path)
            .with_context(|| format!("read StyleProfile {}", style_path.display()))?;
        let is_json = style_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let profile = parse_style_profile_str(&raw, is_json)?;
        if let Some(ref n) = profile.name {
            style_id = n.clone();
        }
        blake3_hex = Some(hash_blake3_hex(raw.as_bytes()));
    } else if a.lut.is_none() {
        bail!("must supply --style <PATH>, --fit-pairs <RAW:TGT>, or --lut <CUBE_PATH>");
    }

    let mut patch = EditPatch::default();
    if a.style.is_some() || !a.fit_pairs.is_empty() {
        patch.style_profile_ref = Some(PatchValue::Set(StyleProfileRef {
            profile_id: style_id,
            blake3: blake3_hex,
            adaptive_mode: Some(a.adaptive_mode),
            strength: a.strength.clamp(0.0, 1.0),
        }));
    }
    if let Some(ref lut_path) = a.lut {
        let raw_str = std::fs::read_to_string(lut_path)
            .with_context(|| format!("read LUT {}", lut_path.display()))?;
        let _parsed_lut = parse_cube_lut_str(&raw_str, &exec_opts.budget)
            .with_context(|| format!("validate .cube LUT {}", lut_path.display()))?;
        let lut_hash = hash_blake3_hex(raw_str.as_bytes());
        patch.lut_ref = Some(PatchValue::Set(mudroom_catalog::LutRef {
            blake3: Some(lut_hash),
            path_hint: Some(lut_path.display().to_string()),
            intensity: a.lut_intensity.clamp(0.0, 1.0),
        }));
    }

    let selector = a.target.selector()?;
    let fork_from = a.target.fork_variant()?;
    let plan = plan_edit_patch(
        &state,
        &selector,
        &a.target.variant,
        fork_from.as_ref(),
        &patch,
        "mud edit apply-style",
        &exec_opts,
    )?;
    finalize_edit_plan(&a.target, catalog, state, plan, &exec_opts, json, ndjson)
}

fn cmd_edit_auto_level(a: AutoLevelArgs, json: bool, ndjson: bool) -> Result<()> {
    let mut auto_ops = vec![AutoOp::AutoLevel {
        target_clip_pct: Some(a.target_clip_pct),
    }];
    if a.auto_wb {
        auto_ops.push(AutoOp::AutoWb);
    }
    let patch = EditPatch {
        auto_ops,
        ..Default::default()
    };
    let (catalog, root) = CatalogTarget::open_existing(a.target.catalog.as_deref())?;
    let (state, _) = catalog.load_state_and_events()?;
    let selector = a.target.selector()?;
    let fork_from = a.target.fork_variant()?;
    let exec_opts = a.target.exec_options(root.as_deref());
    let plan = plan_edit_patch(
        &state,
        &selector,
        &a.target.variant,
        fork_from.as_ref(),
        &patch,
        "mud edit auto-level",
        &exec_opts,
    )?;
    finalize_edit_plan(&a.target, catalog, state, plan, &exec_opts, json, ndjson)
}

fn cmd_edit_crop(a: CropEditArgs, json: bool, ndjson: bool) -> Result<()> {
    let mut patch = EditPatch::default();
    if a.clear {
        patch.crop = Some(PatchValue::Clear);
        patch.rotation_deg = Some(ScalarOp::Clear);
    } else {
        if let Some(rot) = a.rotate {
            patch.rotation_deg = Some(ScalarOp::Set(rot));
        }
        if let Some(ref rect_str) = a.rect {
            let parts: Vec<f64> = rect_str
                .split(',')
                .map(|s| s.trim().parse::<f64>())
                .collect::<std::result::Result<Vec<_>, _>>()
                .with_context(|| format!("parse --rect '{rect_str}' (expected 'l,t,r,b')"))?;
            if parts.len() != 4 {
                bail!("--rect must have 4 comma-separated floats 'left,top,right,bottom'");
            }
            let crop = CropRect {
                left: parts[0],
                top: parts[1],
                right: parts[2],
                bottom: parts[3],
                angle_deg: a.rotate.unwrap_or(0.0),
            };
            crop.validate()?;
            patch.crop = Some(PatchValue::Set(crop));
        }
        if a.auto_horizon {
            patch.auto_ops.push(AutoOp::AutoHorizon {
                max_deg: Some(15.0),
            });
        }
        if a.auto_crop {
            let aspect = if let Some(ref ar_s) = a.aspect {
                let (w_s, h_s) = ar_s
                    .split_once(':')
                    .ok_or_else(|| anyhow!("--aspect '{ar_s}' must be 'W:H'"))?;
                Some((w_s.trim().parse::<u32>()?, h_s.trim().parse::<u32>()?))
            } else {
                None
            };
            patch.auto_ops.push(AutoOp::AutoCrop { aspect });
        }
    }

    let (catalog, root) = CatalogTarget::open_existing(a.target.catalog.as_deref())?;
    let (state, _) = catalog.load_state_and_events()?;
    let selector = a.target.selector()?;
    let fork_from = a.target.fork_variant()?;
    let exec_opts = a.target.exec_options(root.as_deref());
    let plan = plan_edit_patch(
        &state,
        &selector,
        &a.target.variant,
        fork_from.as_ref(),
        &patch,
        "mud edit crop",
        &exec_opts,
    )?;
    finalize_edit_plan(&a.target, catalog, state, plan, &exec_opts, json, ndjson)
}

#[derive(Serialize)]
struct VariantListEntry {
    asset_id: AssetId,
    variants: Vec<Variant>,
}

fn cmd_edit_variants(a: VariantsArgs, json: bool, ndjson: bool) -> Result<()> {
    match a.cmd {
        VariantsCmd::List(target_args) => {
            let (catalog, _) = CatalogTarget::open_existing(target_args.catalog.as_deref())?;
            let (state, _) = catalog.load_state_and_events()?;
            let selector = target_args.selector()?;
            let targets = select_edit_targets(&state, &selector, "*", None)?;
            let mut by_asset: BTreeMap<[u8; 32], (AssetId, Vec<Variant>)> = BTreeMap::new();
            for (asset, vid, _) in targets {
                let var = asset
                    .variants
                    .get(&vid)
                    .cloned()
                    .unwrap_or_else(Variant::master);
                by_asset
                    .entry(*asset.id.0.as_bytes())
                    .or_insert_with(|| (asset.id, Vec::new()))
                    .1
                    .push(var);
            }
            let out: Vec<VariantListEntry> = by_asset
                .into_values()
                .map(|(asset_id, variants)| VariantListEntry { asset_id, variants })
                .collect();
            if ndjson {
                for row in &out {
                    emit_ndjson_line(row)?;
                }
                return Ok(());
            }
            emit(json, &out, || {
                for row in &out {
                    let ids: Vec<&str> = row.variants.iter().map(|v| v.id.as_str()).collect();
                    println!("{} -> [{}]", row.asset_id, ids.join(", "));
                }
            })
        }
        VariantsCmd::Fork {
            target,
            new_variant,
            name,
        } => {
            let new_vid = VariantId::parse(&new_variant)?;
            let (mut catalog, _) = CatalogTarget::open_existing(target.catalog.as_deref())?;
            let (mut state, _) = catalog.load_state_and_events()?;
            let selector = target.selector()?;
            let src_vid = VariantId::parse(&target.variant)?;
            let targets = select_edit_targets(&state, &selector, target.variant.as_str(), None)?;
            let now_ms = now_utc_ms();
            let mut clock = catalog.new_clock(&state, now_ms)?;
            let first_ts = clock.tick(now_ms);
            let batch_id = BatchId::generate(
                &first_ts.actor_id,
                first_ts.wall_ms,
                first_ts.logical,
                "mud edit variants fork",
            );
            let mut events = Vec::new();
            for (asset, _, _) in &targets {
                let base = asset
                    .variants
                    .get(&src_vid)
                    .cloned()
                    .unwrap_or_else(Variant::master);
                let forked = Variant {
                    id: new_vid.clone(),
                    name: name.clone(),
                    is_master: false,
                    look_profile_id: base.look_profile_id,
                    edit_delta: base.edit_delta,
                    foreign_passthrough: BTreeMap::new(),
                };
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::UpsertVariant {
                        asset_id: asset.id,
                        variant: forked,
                    },
                )?);
            }
            if !target.dry_run {
                state.apply_events(&events)?;
                catalog.commit_events(&events, &state)?;
            }
            let payload = serde_json::json!({
                "batch_id": batch_id,
                "forked": targets.len(),
                "variant_id": new_vid,
                "dry_run": target.dry_run,
            });
            if ndjson {
                return emit_ndjson_line(&payload);
            }
            emit(json, &payload, || {
                println!("forked {} variant(s) as '{}'", targets.len(), new_vid);
            })
        }
        VariantsCmd::Delete { target, variant_id } => {
            let vid = VariantId::parse(&variant_id)?;
            if vid == VariantId::master() {
                bail!("cannot delete 'master' variant");
            }
            let (mut catalog, _) = CatalogTarget::open_existing(target.catalog.as_deref())?;
            let (mut state, _) = catalog.load_state_and_events()?;
            let selector = target.selector()?;
            let targets = select_edit_targets(&state, &selector, variant_id.as_str(), None)?;
            let now_ms = now_utc_ms();
            let mut clock = catalog.new_clock(&state, now_ms)?;
            let first_ts = clock.tick(now_ms);
            let batch_id = BatchId::generate(
                &first_ts.actor_id,
                first_ts.wall_ms,
                first_ts.logical,
                "mud edit variants delete",
            );
            let mut events = Vec::new();
            for (asset, _, _) in &targets {
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::RemoveVariant {
                        asset_id: asset.id,
                        variant_id: vid.clone(),
                    },
                )?);
            }
            if !target.dry_run {
                state.apply_events(&events)?;
                catalog.commit_events(&events, &state)?;
            }
            let payload = serde_json::json!({
                "batch_id": batch_id,
                "deleted": targets.len(),
                "variant_id": vid,
                "dry_run": target.dry_run,
            });
            if ndjson {
                return emit_ndjson_line(&payload);
            }
            emit(json, &payload, || {
                println!("removed {} variant(s) '{}'", targets.len(), vid);
            })
        }
        VariantsCmd::Promote {
            target,
            from_variant,
        } => {
            let src_vid = VariantId::parse(&from_variant)?;
            let (mut catalog, _) = CatalogTarget::open_existing(target.catalog.as_deref())?;
            let (mut state, _) = catalog.load_state_and_events()?;
            let selector = target.selector()?;
            let targets = select_edit_targets(&state, &selector, from_variant.as_str(), None)?;
            let now_ms = now_utc_ms();
            let mut clock = catalog.new_clock(&state, now_ms)?;
            let first_ts = clock.tick(now_ms);
            let batch_id = BatchId::generate(
                &first_ts.actor_id,
                first_ts.wall_ms,
                first_ts.logical,
                "mud edit variants promote",
            );
            let mut events = Vec::new();
            for (asset, _, _) in &targets {
                let Some(src) = asset.variants.get(&src_vid) else {
                    continue;
                };
                let promoted = Variant {
                    id: VariantId::master(),
                    name: None,
                    is_master: true,
                    look_profile_id: src.look_profile_id.clone(),
                    edit_delta: src.edit_delta.clone(),
                    foreign_passthrough: BTreeMap::new(),
                };
                events.push(CatalogEvent::with_batch(
                    clock.tick(now_ms),
                    batch_id.clone(),
                    CatalogOp::UpsertVariant {
                        asset_id: asset.id,
                        variant: promoted,
                    },
                )?);
            }
            if !target.dry_run {
                state.apply_events(&events)?;
                catalog.commit_events(&events, &state)?;
            }
            let payload = serde_json::json!({
                "batch_id": batch_id,
                "promoted": events.len(),
                "from_variant": src_vid,
                "dry_run": target.dry_run,
            });
            if ndjson {
                return emit_ndjson_line(&payload);
            }
            emit(json, &payload, || {
                println!(
                    "promoted {} variant(s) from '{}' to master",
                    events.len(),
                    src_vid
                );
            })
        }
    }
}

fn cmd_edit_undo_batch(a: UndoBatchArgs, json: bool, ndjson: bool) -> Result<()> {
    let bid = BatchId::parse(&a.batch_id)?;
    let (mut catalog, _) = CatalogTarget::open_existing(a.catalog.as_deref())?;
    let (mut state, events_log) = catalog.load_state_and_events()?;
    let now_ms = now_utc_ms();
    let mut clock = catalog.new_clock(&state, now_ms)?;
    let (events, report) = undo_batch(
        &mut state,
        &events_log,
        &mut clock,
        now_ms,
        &bid,
        a.on_conflict.into(),
    )?;
    if !a.dry_run {
        catalog.commit_events(&events, &state)?;
    }
    if ndjson {
        return emit_ndjson_line(&report);
    }
    emit(json, &report, || {
        println!(
            "reverted={} undo_batch={} restored={} removed={} conflicts={} skipped={}",
            report.reverted_batch_id,
            report.undo_batch_id,
            report.restored_variants,
            report.removed_variants,
            report.conflicts.len(),
            report.skipped.len()
        );
    })
}

fn cmd_edit_triage(a: TriageArgs, json: bool, ndjson: bool) -> Result<()> {
    let bid = BatchId::parse(&a.batch_id)?;
    let (catalog, _) = CatalogTarget::open_existing(a.catalog.as_deref())?;
    let (state, _) = catalog.load_state_and_events()?;
    let meta = state
        .get_batch(&bid)
        .ok_or_else(|| anyhow!("batch '{bid}' not found"))?;
    let mut flagged = Vec::new();
    for pv in &meta.prior_variants {
        if let Some(asset) = state.get_asset(pv.asset_id)
            && let Some(var) = asset.variants.get(&pv.variant_id)
            && let Some(solve_info) = var.edit_delta.extra.get("mudroom.look_solve_v1")
        {
            let status = solve_info
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            if matches!(status, "outlier" | "clamped") {
                flagged.push(serde_json::json!({
                    "asset_id": pv.asset_id,
                    "variant_id": pv.variant_id,
                    "status": status,
                    "solve": solve_info,
                }));
            }
        }
    }
    if ndjson {
        for item in &flagged {
            emit_ndjson_line(item)?;
        }
        return emit_ndjson_line(&serde_json::json!({
            "kind": "summary",
            "batch_id": meta.batch_id,
            "command": meta.command,
            "target_count": meta.target_count,
            "flagged_count": flagged.len(),
        }));
    }
    let out = serde_json::json!({
        "batch_id": meta.batch_id,
        "command": meta.command,
        "target_count": meta.target_count,
        "flagged": flagged,
    });
    emit(json, &out, || {
        println!(
            "batch={} command=\"{}\" targets={} flagged={}",
            meta.batch_id,
            meta.command,
            meta.target_count,
            flagged.len()
        );
    })
}

#[cfg(test)]
mod tests {
    use super::parse_tone_curve_arg;

    #[test]
    fn parse_tone_curve_arg_validates_points_and_bounds() {
        let ok = parse_tone_curve_arg("0:0, 0.25:0.35, 0.75:0.80, 1:1").unwrap();
        assert_eq!(ok.len(), 4);
        assert!(parse_tone_curve_arg("0:0").is_err());
        assert!(parse_tone_curve_arg("0:0,0.6:0.5,0.4:0.7").is_err());
        assert!(parse_tone_curve_arg("0:0,NaN:0.5").is_err());
        assert!(parse_tone_curve_arg("0:0,1.2:0.5").is_err());
    }
}
