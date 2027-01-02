//! Pure-Rust UI/API surface extractor, direct test-coverage evaluator,
//! downstream `--affected` resolver, self-updating baseline/ratchet writer,
//! and optional Chrome CDP `--live` / `--screenshots` cross-checker.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::emit;

const MAP_SCHEMA_VERSION: u32 = 1;
const DEFAULT_SPEC_UPDATED: &str = "2027-01-02";
const DEFAULT_MAX_HOLES: usize = 200;
const DEFAULT_CDP_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_VIEWPORTS: &str = "1280x800,390x844";

const MAP_EXAMPLES: &str = "\
Examples:
  mud map extract --json
  mud map coverage --holes
  mud map coverage --update
  mud map coverage --affected HEAD --checklist --json
  mud map extract --live --screenshots --out /tmp/mud_map_cdp";

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MapFormat {
    Json,
    Md,
    Both,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MapScheme {
    Dark,
    Light,
}

impl MapScheme {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub(crate) enum MapCommand {
    /// Extract deterministic map.json from code (and optional --live DOM).
    Extract,
    /// Extract and evaluate direct test coverage, holes, and downstream artifacts.
    Coverage,
}

#[derive(Args, Debug, Clone, Default)]
#[command(after_help = MAP_EXAMPLES)]
pub(crate) struct MapArgs {
    #[command(subcommand)]
    pub command: Option<MapCommand>,
    /// Repository root containing Cargo.toml, web/, and verifiers/ (default: search cwd ancestors).
    #[arg(long, global = true, value_name = "DIR")]
    pub repo: Option<PathBuf>,
    /// Alias for --repo to override repository root.
    #[arg(long, global = true, value_name = "DIR")]
    pub root: Option<PathBuf>,
    /// Restrict extraction to a subdirectory (e.g. web or crates/mudroom-server).
    #[arg(long, global = true, value_name = "DIR")]
    pub scope: Option<String>,
    /// Output directory for map.json, coverage.json, coverage_holes.md, checklist.*, and PNGs.
    #[arg(long, global = true, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// Evaluate coverage and print ranked holes summary.
    #[arg(long, global = true)]
    pub holes: bool,
    /// Maximum holes shown in Markdown output (default: 200; 0 shows all).
    #[arg(long = "max-holes", global = true, value_name = "N")]
    pub max_holes: Option<usize>,
    /// Exit non-zero when one or more uncovered holes remain.
    #[arg(long = "fail-on-holes", global = true)]
    pub fail_on_holes: bool,
    /// Exit non-zero when current coverage drops below verifiers/ui_coverage_ratchet.toml.
    #[arg(long = "check-ratchet", global = true)]
    pub check_ratchet: bool,
    /// Filter to items affected by changed files (optional git ref).
    #[arg(long, global = true, num_args = 0..=1, default_missing_value = "", value_name = "REF")]
    pub affected: Option<String>,
    /// Comma-separated changed file paths (repeatable; implies --affected).
    #[arg(long, global = true, value_name = "PATHS")]
    pub files: Vec<String>,
    /// Emit agent-ready verification checklist (checklist.json and checklist.md).
    #[arg(long, global = true)]
    pub checklist: bool,
    /// Self-update checked-in specs/ui-map.json, specs/ui-coverage-holes.md, specs/ui-checklist.*, and verifiers/ui_coverage_ratchet.toml.
    #[arg(long, global = true)]
    pub update: bool,
    /// Allow lowering verifiers/ui_coverage_ratchet.toml floors during --update.
    #[arg(long = "reset-ratchet", global = true)]
    pub reset_ratchet: bool,
    /// Output format for stdout (json, md, or both; `both` prints Markdown to stdout with gallery link if --screenshots).
    #[arg(long, global = true, value_enum, value_name = "FMT")]
    pub format: Option<MapFormat>,
    /// Augment map.json with live headless Chrome CDP DOM crawl via ui_e2e_harness.
    #[arg(long, global = true)]
    pub live: bool,
    /// Capture PNG screenshots + index.html gallery across viewports via Chrome CDP (requires --out).
    #[arg(long, global = true)]
    pub screenshots: bool,
    /// Connect --live/--screenshots to an already-running server URL.
    #[arg(long, global = true, value_name = "URL")]
    pub url: Option<String>,
    /// Comma-separated substring filter for --live/--screenshots.
    #[arg(long, global = true, value_name = "TERMS")]
    pub filter: Option<String>,
    /// Comma-separated WxH viewport list (default: 1280x800,390x844).
    #[arg(long, global = true, value_name = "LIST")]
    pub viewports: Option<String>,
    /// Color scheme for CDP capture (default: dark).
    #[arg(long, global = true, value_enum, value_name = "SCHEME")]
    pub scheme: Option<MapScheme>,
    /// Per-view CDP navigation timeout in milliseconds (default: 15000).
    #[arg(long = "timeout-ms", global = true, value_name = "MS")]
    pub timeout_ms: Option<u64>,
    /// Explicit Chrome/Chromium binary path for --live/--screenshots.
    #[arg(long, global = true, value_name = "PATH")]
    pub chrome: Option<PathBuf>,
    /// Explicit ui_e2e_harness binary path for --live/--screenshots.
    #[arg(long = "harness-bin", global = true, value_name = "PATH")]
    pub harness_bin: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SurfaceKind {
    View,
    Modal,
    Endpoint,
    Action,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ElementSelectors {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub testid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub testid_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aria_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub classes: Vec<String>,
}

impl ElementSelectors {
    fn is_empty(&self) -> bool {
        self.id.is_none()
            && self.testid.is_none()
            && self.testid_prefix.is_none()
            && self.role.is_none()
            && self.aria_label.is_none()
            && self.title.is_none()
            && self.placeholder.is_none()
            && self.name.is_none()
            && self.href.is_none()
            && self.classes.is_empty()
    }

    fn has_stable_selector(&self) -> bool {
        self.testid.is_some()
            || self.testid_prefix.is_some()
            || self.id.is_some()
            || self.aria_label.is_some()
            || self.title.is_some()
            || self.name.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ViewEntry {
    pub id: String,
    pub kind: SurfaceKind,
    pub subtype: String,
    pub package: String,
    pub file: String,
    pub line: usize,
    pub label: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tabs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selectors: Option<ElementSelectors>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_verified: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub live_views: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ModalEntry {
    pub id: String,
    pub kind: SurfaceKind,
    pub subtype: String,
    pub package: String,
    pub file: String,
    pub line: usize,
    pub label: String,
    pub tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_label: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selectors: Option<ElementSelectors>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_verified: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub live_views: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EndpointEntry {
    pub id: String,
    pub kind: SurfaceKind,
    pub subtype: String,
    pub package: String,
    pub file: String,
    pub line: usize,
    pub label: String,
    pub method: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_path: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ActionEntry {
    pub id: String,
    pub kind: SurfaceKind,
    pub subtype: String,
    pub package: String,
    pub file: String,
    pub line: usize,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub events: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chord: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_label: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selectors: Option<ElementSelectors>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_verified: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub live_views: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SurfaceCounts {
    pub views: usize,
    pub modals: usize,
    pub endpoints: usize,
    pub actions: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LiveDomElement {
    pub view: String,
    pub tag: String,
    pub role: String,
    pub label: String,
    pub id: String,
    pub testid: String,
    pub aria_label: String,
    pub title: String,
    pub href: String,
    pub classes: Vec<String>,
    pub is_modal: bool,
    pub visible: bool,
    pub focusable: bool,
    pub matched_static_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LiveViewSummary {
    pub view: String,
    pub mounted: bool,
    pub total_elements: usize,
    pub matched_elements: usize,
    pub runtime_only_elements: usize,
    pub modals_observed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LiveCrawlReport {
    pub mode: String,
    pub viewport: String,
    pub views_crawled: Vec<LiveViewSummary>,
    pub total_live_elements: usize,
    pub matched_live_elements: usize,
    pub verified_static_ids: usize,
    pub runtime_only_count: usize,
    pub runtime_only: Vec<LiveDomElement>,
    #[serde(default)]
    pub console_errors: Vec<String>,
    #[serde(default)]
    pub network_failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MapReport {
    pub schema_version: u32,
    pub scope: String,
    pub counts: SurfaceCounts,
    pub views: Vec<ViewEntry>,
    pub modals: Vec<ModalEntry>,
    pub endpoints: Vec<EndpointEntry>,
    pub actions: Vec<ActionEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveCrawlReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CoverageStatus {
    Covered,
    Uncovered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum HolePriority {
    P0,
    P1,
    P2,
    P3,
}

impl HolePriority {
    const fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
            Self::P3 => "P3",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CoverageTier {
    Cdp,
    RustUnit,
    RustIntegration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CoverageItem {
    pub id: String,
    pub kind: SurfaceKind,
    pub subtype: String,
    pub package: String,
    pub file: String,
    pub line: usize,
    pub label: String,
    pub status: CoverageStatus,
    pub priority: HolePriority,
    pub test_files: Vec<String>,
    pub tiers: Vec<CoverageTier>,
    pub matched_signals: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub suggested_test: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selectors: Option<ElementSelectors>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct DimensionStats {
    pub total: usize,
    pub covered: usize,
    pub uncovered: usize,
    pub pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PackageCoverage {
    pub package: String,
    pub views: DimensionStats,
    pub modals: DimensionStats,
    pub endpoints: DimensionStats,
    pub actions: DimensionStats,
    pub overall: DimensionStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CoverageSummary {
    pub views: DimensionStats,
    pub modals: DimensionStats,
    pub endpoints: DimensionStats,
    pub actions: DimensionStats,
    pub overall: DimensionStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HolesByPriority {
    #[serde(rename = "P0")]
    pub p0: usize,
    #[serde(rename = "P1")]
    pub p1: usize,
    #[serde(rename = "P2")]
    pub p2: usize,
    #[serde(rename = "P3")]
    pub p3: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CoverageReport {
    pub schema_version: u32,
    pub scope: String,
    pub test_files_scanned: usize,
    pub inline_rust_test_files: usize,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub affected_files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub affected_tests: Vec<String>,
    pub summary: CoverageSummary,
    pub by_package: Vec<PackageCoverage>,
    pub holes_by_priority: HolesByPriority,
    pub items: Vec<CoverageItem>,
    pub holes: Vec<CoverageItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChecklistEntry {
    pub id: String,
    pub priority: HolePriority,
    pub status: CoverageStatus,
    pub kind: SurfaceKind,
    pub subtype: String,
    pub package: String,
    pub location: String,
    pub label: String,
    pub suggested_test: String,
    pub check: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChecklistReport {
    pub schema_version: u32,
    pub scope: String,
    pub mode: String,
    pub total: usize,
    pub items: Vec<ChecklistEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ItemCoverageStamp {
    pub status: CoverageStatus,
    pub priority: HolePriority,
    pub tiers: Vec<CoverageTier>,
    pub test_files: Vec<String>,
    pub matched_signals: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub suggested_test: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StampedViewEntry {
    #[serde(flatten)]
    pub entry: ViewEntry,
    pub coverage: ItemCoverageStamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StampedModalEntry {
    #[serde(flatten)]
    pub entry: ModalEntry,
    pub coverage: ItemCoverageStamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StampedEndpointEntry {
    #[serde(flatten)]
    pub entry: EndpointEntry,
    pub coverage: ItemCoverageStamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StampedActionEntry {
    #[serde(flatten)]
    pub entry: ActionEntry,
    pub coverage: ItemCoverageStamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CheckedInUiMap {
    pub schema_version: u32,
    pub scope: String,
    pub counts: SurfaceCounts,
    pub summary: CoverageSummary,
    pub holes_by_priority: HolesByPriority,
    pub by_package: Vec<PackageCoverage>,
    pub views: Vec<StampedViewEntry>,
    pub modals: Vec<StampedModalEntry>,
    pub endpoints: Vec<StampedEndpointEntry>,
    pub actions: Vec<StampedActionEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UiCoverageRatchet {
    pub schema_version: u32,
    pub min_overall_pct: f64,
    pub min_views_pct: f64,
    pub min_modals_pct: f64,
    pub min_endpoints_pct: f64,
    pub min_actions_pct: f64,
    pub max_p0_holes: usize,
}

#[derive(Debug, Clone)]
struct InlineRustTestBlock {
    rel_path: String,
    pkg: String,
    content: String,
}

#[derive(Debug, Clone)]
struct ExtractContext {
    map: MapReport,
    inline_rust_tests: Vec<InlineRustTestBlock>,
    imports_by_file: BTreeMap<String, Vec<String>>,
    api_refs_by_file: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone)]
struct IndexedTestFile {
    display_path: String,
    pkg: String,
    tier: CoverageTier,
    code: String,
    literals: BTreeSet<String>,
    path_literals: Vec<String>,
    methods: BTreeSet<String>,
}

// ---------------------------------------------------------------------------
// Entrypoint & CLI orchestration
// ---------------------------------------------------------------------------

pub(crate) fn cmd_map(args: MapArgs, global_json: bool) -> Result<()> {
    let explicit_cmd = args.command.clone();
    let run_coverage = matches!(explicit_cmd, Some(MapCommand::Coverage))
        || (explicit_cmd.is_none()
            && (args.holes
                || args.fail_on_holes
                || args.check_ratchet
                || args.affected.is_some()
                || !args.files.is_empty()
                || args.checklist
                || args.update
                || args.reset_ratchet));

    if args.screenshots && args.out.is_none() {
        bail!("--screenshots requires --out <DIR>");
    }
    if args.viewports.is_some() {
        let _ = parse_viewports(args.viewports.as_deref())?;
    }
    if !run_coverage && (args.check_ratchet || args.fail_on_holes) {
        bail!(
            "--check-ratchet and --fail-on-holes require coverage evaluation (use `mud map coverage`)"
        );
    }

    let root = resolve_repo_root(args.root.as_deref().or(args.repo.as_deref()))?;
    let scope_rel = normalize_scope(&root, args.scope.as_deref())?;
    let wants_affected = args.affected.is_some() || !args.files.is_empty();

    if args.update && (scope_rel != "." || wants_affected || args.live || args.screenshots) {
        bail!(
            "--update requires full unscoped static evaluation (cannot combine with --scope, --affected, --files, --live, or --screenshots)"
        );
    }
    if args.check_ratchet && (scope_rel != "." || wants_affected) {
        bail!("--check-ratchet cannot be combined with --scope, --affected, or --files");
    }

    let mut ctx = extract_surface(&root, &scope_rel)?;
    let mut report = if run_coverage {
        Some(evaluate_coverage(&root, &ctx, Vec::new(), Vec::new()))
    } else {
        None
    };

    let mut changed_files: Option<Vec<String>> = None;
    if wants_affected {
        let base_ref = args
            .affected
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let direct_changed = collect_changed_files(&root, &args.files, base_ref)?;
        changed_files = Some(direct_changed.clone());
        let (affected_files, affected_ids) = resolve_affected(&ctx, &direct_changed, &scope_rel);
        let affected_tests = derive_affected_tests(&root, &affected_files, &affected_ids);

        if let Some(cov) = report.take() {
            let changed_set: BTreeSet<&str> = direct_changed.iter().map(String::as_str).collect();
            let mut ids = affected_ids;
            let subset: Vec<CoverageItem> = cov
                .items
                .into_iter()
                .filter(|it| {
                    ids.contains(&it.id)
                        || it.test_files.iter().any(|tf| {
                            let base = tf.strip_suffix("#cfg(test)").unwrap_or(tf.as_str());
                            changed_set.contains(base)
                        })
                })
                .collect();
            for it in &subset {
                ids.insert(it.id.clone());
            }
            ctx.map = filter_map_by_ids(&ctx.map, &ids);
            report = Some(build_coverage_report_from_items(
                &ctx.map.scope,
                subset,
                cov.test_files_scanned,
                cov.inline_rust_test_files,
                affected_files,
                affected_tests,
            ));
        } else {
            ctx.map = filter_map_by_ids(&ctx.map, &affected_ids);
        }
    }

    let mut screenshot_gallery: Option<String> = None;
    let mut screenshot_count = 0usize;
    if args.live || args.screenshots {
        let cdp_res = run_cdp_surface(&root, &ctx.map, &args)?;
        ctx.map = cdp_res.map;
        screenshot_gallery = cdp_res.gallery;
        screenshot_count = cdp_res.screenshot_count;
    }

    let checklist = if args.checklist || args.update {
        report.as_ref().map(|rep| {
            build_checklist(
                rep,
                if changed_files.is_some() {
                    "affected"
                } else {
                    "holes"
                },
            )
        })
    } else {
        None
    };

    let max_holes = args.max_holes.unwrap_or(DEFAULT_MAX_HOLES);

    if args.update {
        let rep = report
            .as_ref()
            .ok_or_else(|| anyhow!("--update requires coverage evaluation"))?;
        let chk = checklist
            .as_ref()
            .ok_or_else(|| anyhow!("--update failed to build checklist"))?;
        let updated_paths = write_checked_in_artifacts(
            &root,
            &ctx.map,
            rep,
            chk,
            DEFAULT_MAX_HOLES,
            args.reset_ratchet,
        )?;
        if !global_json && !matches!(args.format, Some(MapFormat::Json)) {
            for p in updated_paths {
                eprintln!("Updated {p}");
            }
        }
    }

    if let Some(out_dir) = &args.out {
        fs::create_dir_all(out_dir)
            .with_context(|| format!("create output dir {}", out_dir.display()))?;
        let map_path = out_dir.join("map.json");
        write_if_changed(&map_path, &to_pretty_json(&ctx.map)?)?;
        if let Some(rep) = &report {
            write_if_changed(&out_dir.join("coverage.json"), &to_pretty_json(rep)?)?;
            let holes_md = format_coverage_holes_markdown(rep, max_holes, false, None);
            write_if_changed(&out_dir.join("coverage_holes.md"), &holes_md)?;
        }
        if args.checklist
            && let Some(chk) = &checklist
        {
            write_if_changed(&out_dir.join("checklist.json"), &to_pretty_json(chk)?)?;
            let chk_md = format_checklist_markdown(chk, max_holes, false, None);
            write_if_changed(&out_dir.join("checklist.md"), &chk_md)?;
        }
    }

    let eff_format = args.format.unwrap_or(if global_json {
        MapFormat::Json
    } else {
        MapFormat::Both
    });

    match eff_format {
        MapFormat::Json => {
            if let Some(chk) = &checklist
                && args.checklist
                && !args.holes
                && !args.update
            {
                emit(true, chk, || {})?;
            } else if let Some(rep) = &report {
                if explicit_cmd.is_none() && !args.holes && !args.update && !wants_affected {
                    emit(true, &ctx.map, || {})?;
                } else {
                    emit(true, rep, || {})?;
                }
            } else {
                emit(true, &ctx.map, || {})?;
            }
        }
        MapFormat::Md => {
            if let Some(chk) = &checklist
                && args.checklist
                && !args.holes
            {
                print!("{}", format_checklist_markdown(chk, max_holes, false, None));
            } else if let Some(rep) = &report {
                print!(
                    "{}",
                    format_coverage_holes_markdown(rep, max_holes, false, None)
                );
            } else {
                print!("{}", format_map_markdown(&ctx.map));
            }
        }
        MapFormat::Both => {
            if let Some(rep) = &report {
                print!(
                    "{}",
                    format_coverage_holes_markdown(rep, max_holes, false, None)
                );
                if args.checklist
                    && let Some(chk) = &checklist
                {
                    print!("{}", format_checklist_markdown(chk, max_holes, false, None));
                }
            } else {
                print!("{}", format_map_markdown(&ctx.map));
            }
            if let Some(gallery) = &screenshot_gallery {
                println!("Screenshots ({screenshot_count}): {gallery}");
            }
        }
    }

    if args.check_ratchet
        && let Some(rep) = &report
    {
        enforce_ratchet(&root, rep)?;
    }

    if args.fail_on_holes
        && let Some(rep) = &report
        && !rep.holes.is_empty()
    {
        bail!(
            "uncovered UI/API coverage holes remain: {} hole(s) (P0={}, P1={}, P2={}, P3={})",
            rep.holes.len(),
            rep.holes_by_priority.p0,
            rep.holes_by_priority.p1,
            rep.holes_by_priority.p2,
            rep.holes_by_priority.p3,
        );
    }

    Ok(())
}

fn resolve_repo_root(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        let abs =
            fs::canonicalize(p).with_context(|| format!("resolve repo root {}", p.display()))?;
        return Ok(abs);
    }
    let cwd = env::current_dir().context("read current working directory")?;
    for anc in cwd.ancestors() {
        if anc.join("Cargo.toml").is_file()
            && anc.join("web").is_dir()
            && anc.join("verifiers").is_dir()
        {
            return Ok(anc.to_path_buf());
        }
    }
    for anc in cwd.ancestors() {
        if anc.join("Cargo.toml").is_file() {
            return Ok(anc.to_path_buf());
        }
    }
    Ok(cwd)
}

fn normalize_scope(root: &Path, raw_scope: Option<&str>) -> Result<String> {
    let Some(raw) = raw_scope.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(".".to_owned());
    };
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        root.join(raw)
    };
    let canon = fs::canonicalize(&candidate)
        .with_context(|| format!("resolve --scope {}", candidate.display()))?;
    let rel = canon
        .strip_prefix(root)
        .map_err(|_| anyhow!("--scope {} escapes repo root {}", raw, root.display()))?;
    let posix = to_posix(rel);
    if posix.is_empty() {
        Ok(".".to_owned())
    } else {
        Ok(posix)
    }
}

fn to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn slugify(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/') {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 64 {
        out.truncate(64);
        while out.ends_with('-') {
            out.pop();
        }
    }
    if out.is_empty() {
        fallback.to_owned()
    } else {
        out
    }
}

fn infer_package(rel_path: &str) -> String {
    let mut parts = rel_path.split('/').filter(|s| !s.is_empty());
    match (parts.next(), parts.next()) {
        (Some("web"), _) => "web".to_owned(),
        (Some("crates"), Some(crate_name)) => crate_name.to_owned(),
        (Some("verifiers"), _) => "verifiers".to_owned(),
        (Some(top), _) => top.to_owned(),
        (None, _) => "root".to_owned(),
    }
}

fn scope_matches(rel_path: &str, scope_rel: &str) -> bool {
    if scope_rel == "." {
        return true;
    }
    rel_path == scope_rel || rel_path.starts_with(&format!("{scope_rel}/"))
}

// ---------------------------------------------------------------------------
// File discovery & Rust / HTML / JS extraction
// ---------------------------------------------------------------------------

fn walk_repo_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<_> = entries.filter_map(Result::ok).collect();
    sorted.sort_by_key(|e| e.file_name());
    for ent in sorted {
        let name = ent.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let full = ent.path();
        if ft.is_dir() {
            if matches!(
                name_str.as_ref(),
                "target" | "node_modules" | "dist" | "build" | "__pycache__" | ".git"
            ) {
                continue;
            }
            walk_repo_files(root, &full, out);
        } else if ft.is_file()
            && let Ok(rel) = full.strip_prefix(root)
        {
            out.push(to_posix(rel));
        }
    }
}

fn extract_surface(root: &Path, scope_rel: &str) -> Result<ExtractContext> {
    let mut web_files = Vec::new();
    let web_dir = root.join("web");
    if web_dir.is_dir() {
        walk_repo_files(root, &web_dir, &mut web_files);
    }

    let mut rust_files = Vec::new();
    for crate_rel in ["crates/mudroom-server", "crates/mudroom-desktop"] {
        let crate_dir = root.join(crate_rel);
        if crate_dir.is_dir() {
            walk_repo_files(root, &crate_dir, &mut rust_files);
        }
    }

    let mut endpoints = Vec::new();
    let mut inline_rust_tests = Vec::new();
    let mut accum = JsSurfaceAccum::default();

    for rel in &web_files {
        if !scope_matches(rel, scope_rel) {
            continue;
        }
        let full = root.join(rel);
        let Ok(src) = fs::read_to_string(&full) else {
            continue;
        };
        if rel.ends_with(".html") {
            extract_html_surface(rel, &src, &mut accum.actions);
        } else if rel.ends_with(".js") {
            let pkg = infer_package(rel);
            extract_js_surface(root, rel, &pkg, &src, &mut accum);
        }
    }

    let mut views = accum.views;
    let mut modals = accum.modals;
    let mut actions = accum.actions;
    let imports_by_file = accum.imports_by_file;
    let api_refs_by_file = accum.api_refs_by_file;

    for rel in &rust_files {
        if !rel.ends_with(".rs") {
            continue;
        }
        let full = root.join(rel);
        let Ok(src) = fs::read_to_string(&full) else {
            continue;
        };
        let pkg = infer_package(rel);
        if let Some(test_slice) = extract_rust_test_blocks(&src) {
            inline_rust_tests.push(InlineRustTestBlock {
                rel_path: rel.clone(),
                pkg: pkg.clone(),
                content: test_slice,
            });
        }
        if !scope_matches(rel, scope_rel) {
            continue;
        }
        if rel.starts_with("crates/mudroom-server/src/") {
            extract_server_rust_endpoints(rel, &pkg, &src, &mut endpoints);
        } else if rel == "crates/mudroom-server/examples/ui_e2e_harness.rs" {
            extract_harness_sse_endpoint(rel, &pkg, &src, &mut endpoints);
        } else if rel.starts_with("crates/mudroom-desktop/src/") {
            extract_desktop_rust_endpoints(rel, &pkg, &src, &mut endpoints);
        }
    }

    dedup_views(&mut views);
    dedup_modals(&mut modals);
    dedup_endpoints(&mut endpoints);
    sort_actions(&mut actions);

    let views = disambiguate_views(views);
    let modals = disambiguate_modals(modals);
    let endpoints = disambiguate_endpoints(endpoints);
    let actions = disambiguate_actions(actions);

    let counts = SurfaceCounts {
        views: views.len(),
        modals: modals.len(),
        endpoints: endpoints.len(),
        actions: actions.len(),
        total: views.len() + modals.len() + endpoints.len() + actions.len(),
    };

    Ok(ExtractContext {
        map: MapReport {
            schema_version: MAP_SCHEMA_VERSION,
            scope: scope_rel.to_owned(),
            counts,
            views,
            modals,
            endpoints,
            actions,
            live: None,
        },
        inline_rust_tests,
        imports_by_file,
        api_refs_by_file,
    })
}

fn extract_html_surface(rel: &str, src: &str, actions: &mut Vec<ActionEntry>) {
    let pkg = infer_package(rel);
    let mut pos = 0usize;
    while let Some(open_rel) = src[pos..].find('<') {
        let tag_start = pos + open_rel;
        if src[tag_start..].starts_with("<!--") {
            if let Some(end) = src[tag_start + 4..].find("-->") {
                pos = tag_start + 4 + end + 3;
                continue;
            }
            break;
        }
        let Some(close_rel) = src[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + close_rel;
        let inner = &src[tag_start + 1..tag_end];
        pos = tag_end + 1;
        let trimmed = inner.trim();
        if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('!') {
            continue;
        }
        let tag_name = trimmed
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_interactive = matches!(
            tag_name.as_str(),
            "button" | "input" | "select" | "textarea" | "form" | "details" | "summary" | "a"
        );
        if !is_interactive {
            continue;
        }
        let attrs = parse_html_attrs(trimmed);
        if tag_name == "a" && !attrs.contains_key("href") && !attrs.contains_key("role") {
            continue;
        }
        let line = src[..tag_start].bytes().filter(|&b| b == b'\n').count() + 1;
        let id = attrs.get("id").cloned();
        let testid = attrs.get("data-testid").cloned();
        let aria_label = attrs.get("aria-label").cloned();
        let title = attrs.get("title").cloned();
        let placeholder = attrs.get("placeholder").cloned();
        let role = attrs.get("role").cloned();
        let name_attr = attrs.get("name").cloned();
        let href = attrs.get("href").cloned();
        let classes: Vec<String> = attrs
            .get("class")
            .map(|c| {
                let mut v: Vec<String> = c.split_whitespace().map(str::to_owned).collect();
                v.sort();
                v.dedup();
                v
            })
            .unwrap_or_default();
        let label = aria_label
            .clone()
            .or_else(|| title.clone())
            .or_else(|| placeholder.clone())
            .or_else(|| testid.clone())
            .or_else(|| id.clone())
            .unwrap_or_else(|| tag_name.clone());
        let sel = ElementSelectors {
            id,
            testid: testid.clone(),
            testid_prefix: None,
            role,
            aria_label,
            title,
            placeholder,
            name: name_attr,
            href,
            classes,
        };
        let slug_src = testid
            .as_deref()
            .or(sel.id.as_deref())
            .unwrap_or(label.as_str());
        actions.push(ActionEntry {
            id: format!("action:control:{pkg}:{}", slugify(slug_src, &tag_name)),
            kind: SurfaceKind::Action,
            subtype: "control".to_owned(),
            package: pkg.clone(),
            file: rel.to_owned(),
            line,
            label,
            tag: Some(tag_name),
            scope: Some("index".to_owned()),
            events: vec!["click".to_owned()],
            chord: None,
            explicit_label: Some(true),
            selectors: if sel.is_empty() { None } else { Some(sel) },
            live_verified: None,
            live_views: Vec::new(),
        });
    }
}

fn parse_html_attrs(tag_body: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let bytes = tag_body.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < n {
        while i < n && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= n {
            break;
        }
        let k_start = i;
        while i < n && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let key = tag_body[k_start..i].to_ascii_lowercase();
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < n && bytes[i] == b'=' {
            i += 1;
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < n && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let v_start = i;
                while i < n && bytes[i] != quote {
                    i += 1;
                }
                let val = tag_body[v_start..i].to_owned();
                if i < n {
                    i += 1;
                }
                out.insert(key, val);
            } else {
                let v_start = i;
                while i < n && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                out.insert(key, tag_body[v_start..i].to_owned());
            }
        } else if !key.is_empty() {
            out.insert(key, String::new());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal JS tokenizer & Mudroom DOM/view/modal/action extractor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsTokKind {
    Ident(String),
    Str(String),
    Template { prefix: String, dynamic: bool },
    Number,
    Punct(char),
}

#[derive(Debug, Clone)]
struct JsTok {
    kind: JsTokKind,
    line: usize,
}

fn lex_js(src: &str) -> Vec<JsTok> {
    let mut toks = Vec::new();
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut allow_regex = true;

    while i < n {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'/' && allow_regex {
            i += 1;
            let mut in_class = false;
            while i < n {
                let c = bytes[i];
                if c == b'\n' {
                    break;
                }
                if c == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if c == b'[' {
                    in_class = true;
                } else if c == b']' {
                    in_class = false;
                } else if c == b'/' && !in_class {
                    i += 1;
                    while i < n && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    break;
                }
                i += 1;
            }
            allow_regex = false;
            toks.push(JsTok {
                kind: JsTokKind::Number,
                line,
            });
            continue;
        }
        if b == b'\'' || b == b'"' {
            let start_line = line;
            let quote = b;
            i += 1;
            let mut out = String::new();
            while i < n {
                let c = bytes[i];
                if c == b'\n' {
                    line += 1;
                    break;
                }
                if c == quote {
                    i += 1;
                    break;
                }
                if c == b'\\' && i + 1 < n {
                    let esc = bytes[i + 1];
                    match esc {
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'u' => {
                            if i + 5 < n
                                && let Some(hex) = src.get(i + 2..i + 6)
                                && let Ok(cp) = u32::from_str_radix(hex, 16)
                                && let Some(ch) = char::from_u32(cp)
                            {
                                out.push(ch);
                                i += 6;
                                continue;
                            }
                            out.push('u');
                        }
                        _ => out.push(esc as char),
                    }
                    i += 2;
                    continue;
                }
                let ch_start = i;
                while i < n && (bytes[i] & 0xC0) == 0x80 {
                    i += 1;
                }
                if ch_start == i {
                    let ch = src[i..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    i += ch.len_utf8();
                } else {
                    i += 1;
                }
            }
            allow_regex = false;
            toks.push(JsTok {
                kind: JsTokKind::Str(out),
                line: start_line,
            });
            continue;
        }
        if b == b'`' {
            let start_line = line;
            i += 1;
            let mut prefix = String::new();
            let mut dynamic = false;
            let mut saw_interp = false;
            let mut brace_depth = 0usize;
            while i < n {
                let c = bytes[i];
                if c == b'\n' {
                    line += 1;
                }
                if c == b'\\' && i + 1 < n {
                    let next = src[i + 1..].chars().next().unwrap_or('\0');
                    if !saw_interp {
                        prefix.push(next);
                    }
                    i += 1 + next.len_utf8();
                    continue;
                }
                if c == b'`' && brace_depth == 0 {
                    i += 1;
                    break;
                }
                if c == b'$' && i + 1 < n && bytes[i + 1] == b'{' && brace_depth == 0 {
                    dynamic = true;
                    saw_interp = true;
                    brace_depth = 1;
                    i += 2;
                    continue;
                }
                if brace_depth > 0 {
                    if c == b'{' {
                        brace_depth += 1;
                    } else if c == b'}' {
                        brace_depth -= 1;
                    }
                    i += 1;
                    continue;
                }
                let ch = src[i..].chars().next().unwrap_or('\0');
                if !saw_interp {
                    prefix.push(ch);
                }
                i += ch.len_utf8();
            }
            allow_regex = false;
            toks.push(JsTok {
                kind: JsTokKind::Template { prefix, dynamic },
                line: start_line,
            });
            continue;
        }
        if b.is_ascii_digit() {
            while i < n
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            allow_regex = false;
            toks.push(JsTok {
                kind: JsTokKind::Number,
                line,
            });
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            while i < n
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let ident = src[start..i].to_owned();
            allow_regex = matches!(
                ident.as_str(),
                "return" | "throw" | "case" | "else" | "in" | "of" | "typeof" | "await" | "new"
            );
            toks.push(JsTok {
                kind: JsTokKind::Ident(ident),
                line,
            });
            continue;
        }
        let ch = b as char;
        allow_regex = matches!(
            ch,
            '(' | '['
                | '{'
                | ','
                | ';'
                | ':'
                | '='
                | '!'
                | '&'
                | '|'
                | '?'
                | '+'
                | '-'
                | '*'
                | '%'
                | '<'
                | '>'
                | '^'
                | '~'
        );
        toks.push(JsTok {
            kind: JsTokKind::Punct(ch),
            line,
        });
        i += 1;
    }
    toks
}

fn find_matching(toks: &[JsTok], open_idx: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in toks.iter().enumerate().skip(open_idx) {
        match tok.kind {
            JsTokKind::Punct(c) if c == open => depth += 1,
            JsTokKind::Punct(c) if c == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(toks: &[JsTok], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut args = Vec::new();
    let mut cur_start = start;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    for (idx, tok) in toks.iter().enumerate().take(end).skip(start) {
        match tok.kind {
            JsTokKind::Punct('(') => paren += 1,
            JsTokKind::Punct(')') => paren = paren.saturating_sub(1),
            JsTokKind::Punct('{') => brace += 1,
            JsTokKind::Punct('}') => brace = brace.saturating_sub(1),
            JsTokKind::Punct('[') => bracket += 1,
            JsTokKind::Punct(']') => bracket = bracket.saturating_sub(1),
            JsTokKind::Punct(',') if paren == 0 && brace == 0 && bracket == 0 => {
                if cur_start < idx {
                    args.push((cur_start, idx));
                }
                cur_start = idx + 1;
            }
            _ => {}
        }
    }
    if cur_start < end {
        args.push((cur_start, end));
    }
    args
}

#[derive(Debug, Clone)]
enum JsVal {
    Static(String),
    DynamicPrefix(String),
    Bool(bool),
    Ident,
    Other,
}

impl JsVal {
    fn as_static(&self) -> Option<&str> {
        match self {
            Self::Static(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        }
    }
}

fn parse_js_obj_props(toks: &[JsTok], start: usize, end: usize) -> BTreeMap<String, JsVal> {
    let mut props = BTreeMap::new();
    if start >= end || !matches!(toks[start].kind, JsTokKind::Punct('{')) {
        return props;
    }
    let Some(close_brace) = find_matching(toks, start, '{', '}') else {
        return props;
    };
    let inner_end = close_brace.min(end);
    for (f_start, f_end) in split_top_level_commas(toks, start + 1, inner_end) {
        if f_start >= f_end {
            continue;
        }
        let key = match &toks[f_start].kind {
            JsTokKind::Ident(k) | JsTokKind::Str(k) => k.clone(),
            _ => continue,
        };
        if f_start + 1 < f_end && matches!(toks[f_start + 1].kind, JsTokKind::Punct(':')) {
            let v_start = f_start + 2;
            let val = eval_simple_js_expr(toks, v_start, f_end);
            props.insert(key, val);
        } else if f_start + 1 == f_end {
            props.insert(key, JsVal::Ident);
        }
    }
    props
}

fn eval_simple_js_expr(toks: &[JsTok], start: usize, end: usize) -> JsVal {
    if start >= end {
        return JsVal::Other;
    }
    if end == start + 1 {
        return match &toks[start].kind {
            JsTokKind::Str(s) => JsVal::Static(s.clone()),
            JsTokKind::Template { prefix, dynamic } => {
                if *dynamic {
                    JsVal::DynamicPrefix(prefix.clone())
                } else {
                    JsVal::Static(prefix.clone())
                }
            }
            JsTokKind::Ident(id) if id == "true" => JsVal::Bool(true),
            JsTokKind::Ident(id) if id == "false" => JsVal::Bool(false),
            JsTokKind::Ident(_) => JsVal::Ident,
            _ => JsVal::Other,
        };
    }
    // Handle conditional ternary `cond ? 'a' : 'b'` by picking first string literal if obvious
    for tok in toks.iter().take(end).skip(start) {
        if let JsTokKind::Template {
            prefix,
            dynamic: true,
        } = &tok.kind
            && !prefix.is_empty()
        {
            return JsVal::DynamicPrefix(prefix.clone());
        }
    }
    JsVal::Other
}

fn extract_child_label(toks: &[JsTok], start: usize, end: usize) -> Option<String> {
    if start >= end {
        return None;
    }
    let mut skip_icon_arg = false;
    let mut skip_el_tag = false;
    for idx in start..end {
        if let JsTokKind::Ident(id) = &toks[idx].kind {
            if id == "icon" && idx + 1 < end && matches!(toks[idx + 1].kind, JsTokKind::Punct('('))
            {
                skip_icon_arg = true;
                continue;
            }
            if id == "el" && idx + 1 < end && matches!(toks[idx + 1].kind, JsTokKind::Punct('(')) {
                skip_el_tag = true;
                continue;
            }
        }
        match &toks[idx].kind {
            JsTokKind::Str(s) => {
                if skip_icon_arg {
                    skip_icon_arg = false;
                    continue;
                }
                if skip_el_tag {
                    skip_el_tag = false;
                    continue;
                }
                let t = s.trim();
                if !t.is_empty() && !t.starts_with("./") && !t.starts_with('/') {
                    // Skip css class strings inside nested el('span', { class: ... }, 'Text')
                    let prev_is_colon =
                        idx > start && matches!(toks[idx - 1].kind, JsTokKind::Punct(':'));
                    if !prev_is_colon {
                        return Some(t.to_owned());
                    }
                }
            }
            JsTokKind::Template {
                prefix,
                dynamic: false,
            } => {
                if skip_icon_arg {
                    skip_icon_arg = false;
                    continue;
                }
                if skip_el_tag {
                    skip_el_tag = false;
                    continue;
                }
                let t = prefix.trim();
                if !t.is_empty() {
                    return Some(t.to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

fn resolve_js_import(root: &Path, from_rel: &str, spec: &str) -> Option<String> {
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let from_dir = Path::new(from_rel).parent().unwrap_or(Path::new(""));
    let joined = from_dir.join(spec);
    let mut parts: Vec<String> = Vec::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::CurDir => {}
            _ => {}
        }
    }
    let cand = parts.join("/");
    if root.join(&cand).is_file() {
        return Some(cand);
    }
    None
}

#[derive(Default)]
struct JsSurfaceAccum {
    views: Vec<ViewEntry>,
    modals: Vec<ModalEntry>,
    actions: Vec<ActionEntry>,
    imports_by_file: BTreeMap<String, Vec<String>>,
    api_refs_by_file: BTreeMap<String, Vec<String>>,
}

struct JsFileCtx<'a> {
    rel: &'a str,
    pkg: &'a str,
    scope_name: Option<&'a str>,
}

fn extract_js_surface(root: &Path, rel: &str, pkg: &str, src: &str, accum: &mut JsSurfaceAccum) {
    let views = &mut accum.views;
    let modals = &mut accum.modals;
    let actions = &mut accum.actions;
    let imports_by_file = &mut accum.imports_by_file;
    let api_refs_by_file = &mut accum.api_refs_by_file;
    let toks = lex_js(src);
    let scope_name = Path::new(rel)
        .file_stem()
        .and_then(OsStr::to_str)
        .map(str::to_owned);

    // Track JS imports and /api/ string literals for --affected dependency graph.
    let mut imports = BTreeSet::new();
    let mut api_refs = BTreeSet::new();
    for (idx, tok) in toks.iter().enumerate() {
        if let JsTokKind::Ident(id) = &tok.kind
            && id == "from"
            && idx + 1 < toks.len()
            && let JsTokKind::Str(spec) = &toks[idx + 1].kind
            && let Some(resolved) = resolve_js_import(root, rel, spec)
        {
            imports.insert(resolved);
        }
        if let JsTokKind::Ident(id) = &tok.kind
            && id == "import"
            && idx + 2 < toks.len()
            && matches!(toks[idx + 1].kind, JsTokKind::Punct('('))
            && let JsTokKind::Str(spec) = &toks[idx + 2].kind
            && let Some(resolved) = resolve_js_import(root, rel, spec)
        {
            imports.insert(resolved);
        }
        match &tok.kind {
            JsTokKind::Str(s) if s.starts_with("/api/") => {
                api_refs.insert(s.clone());
            }
            JsTokKind::Template { prefix, .. } if prefix.starts_with("/api/") => {
                api_refs.insert(prefix.clone());
            }
            _ => {}
        }
    }
    if !imports.is_empty() {
        imports_by_file.insert(rel.to_owned(), imports.into_iter().collect());
    }
    if !api_refs.is_empty() {
        api_refs_by_file.insert(rel.to_owned(), api_refs.into_iter().collect());
    }

    // 1. Extract VIEW_LOADERS in app.js (real page views; settings/backoffice/io/ai open sheets)
    if rel == "web/src/app.js" {
        for idx in 0..toks.len() {
            if let JsTokKind::Ident(id) = &toks[idx].kind
                && id == "VIEW_LOADERS"
                && idx + 2 < toks.len()
                && matches!(toks[idx + 1].kind, JsTokKind::Punct('='))
                && matches!(toks[idx + 2].kind, JsTokKind::Punct('{'))
                && let Some(close) = find_matching(&toks, idx + 2, '{', '}')
            {
                for (f_start, f_end) in split_top_level_commas(&toks, idx + 3, close) {
                    if f_start < f_end
                        && let JsTokKind::Ident(vname) = &toks[f_start].kind
                        && matches!(vname.as_str(), "onboarding" | "catalog" | "edit" | "people")
                    {
                        views.push(ViewEntry {
                            id: format!("view:page:{pkg}:{vname}"),
                            kind: SurfaceKind::View,
                            subtype: "page".to_owned(),
                            package: pkg.to_owned(),
                            file: rel.to_owned(),
                            line: toks[f_start].line,
                            label: format!("View {vname}"),
                            name: vname.clone(),
                            scope: scope_name.clone(),
                            tabs: Vec::new(),
                            selectors: Some(ElementSelectors {
                                testid: Some(format!("view-{vname}")),
                                ..Default::default()
                            }),
                            live_verified: None,
                            live_views: Vec::new(),
                        });
                    }
                }
            }
        }
    }

    // 2. Extract Settings accordion sections in backoffice.js
    if rel == "web/src/views/backoffice.js" {
        for idx in 0..toks.len() {
            if let JsTokKind::Ident(id) = &toks[idx].kind
                && id == "buildSections"
                && let Some(ret_idx) = toks[idx..]
                    .iter()
                    .position(|t| matches!(&t.kind, JsTokKind::Ident(s) if s == "return"))
            {
                let arr_start = idx + ret_idx + 1;
                if arr_start < toks.len()
                    && matches!(toks[arr_start].kind, JsTokKind::Punct('['))
                    && let Some(arr_end) = find_matching(&toks, arr_start, '[', ']')
                {
                    for (item_start, item_end) in
                        split_top_level_commas(&toks, arr_start + 1, arr_end)
                    {
                        let props = parse_js_obj_props(&toks, item_start, item_end);
                        let Some(sec_id) = props.get("id").and_then(JsVal::as_static) else {
                            continue;
                        };
                        let title = props
                            .get("title")
                            .and_then(JsVal::as_static)
                            .unwrap_or(sec_id)
                            .to_owned();
                        let testid = props
                            .get("testId")
                            .and_then(JsVal::as_static)
                            .map(str::to_owned);
                        views.push(ViewEntry {
                            id: format!("view:section:{pkg}:{sec_id}"),
                            kind: SurfaceKind::View,
                            subtype: "section".to_owned(),
                            package: pkg.to_owned(),
                            file: rel.to_owned(),
                            line: toks[item_start].line,
                            label: title.clone(),
                            name: sec_id.to_owned(),
                            scope: Some("settings".to_owned()),
                            tabs: Vec::new(),
                            selectors: Some(ElementSelectors {
                                testid,
                                ..Default::default()
                            }),
                            live_verified: None,
                            live_views: Vec::new(),
                        });
                        actions.push(ActionEntry {
                            id: format!("action:control:{pkg}:settings-summary-{sec_id}"),
                            kind: SurfaceKind::Action,
                            subtype: "control".to_owned(),
                            package: pkg.to_owned(),
                            file: rel.to_owned(),
                            line: toks[item_start].line,
                            label: title,
                            tag: Some("summary".to_owned()),
                            scope: Some("settings".to_owned()),
                            events: vec!["click".to_owned()],
                            chord: None,
                            explicit_label: Some(true),
                            selectors: Some(ElementSelectors {
                                testid: Some(format!("settings-summary-{sec_id}")),
                                ..Default::default()
                            }),
                            live_verified: None,
                            live_views: Vec::new(),
                        });
                    }
                }
                break;
            }
        }
    }

    // 3. Extract SETTINGS_SHORTCUTS in settings.js
    if rel == "web/src/views/settings.js" {
        for idx in 0..toks.len() {
            if let JsTokKind::Ident(id) = &toks[idx].kind
                && id == "SETTINGS_SHORTCUTS"
                && idx + 2 < toks.len()
                && matches!(toks[idx + 1].kind, JsTokKind::Punct('='))
                && matches!(toks[idx + 2].kind, JsTokKind::Punct('['))
                && let Some(arr_end) = find_matching(&toks, idx + 2, '[', ']')
            {
                for (pair_start, pair_end) in split_top_level_commas(&toks, idx + 3, arr_end) {
                    if pair_start < pair_end
                        && matches!(toks[pair_start].kind, JsTokKind::Punct('['))
                        && let Some(p_end) = find_matching(&toks, pair_start, '[', ']')
                    {
                        let inner = split_top_level_commas(&toks, pair_start + 1, p_end);
                        if inner.len() >= 2
                            && let (JsVal::Static(chord), JsVal::Static(desc)) = (
                                eval_simple_js_expr(&toks, inner[0].0, inner[0].1),
                                eval_simple_js_expr(&toks, inner[1].0, inner[1].1),
                            )
                        {
                            actions.push(ActionEntry {
                                id: format!(
                                    "action:shortcut:{pkg}:{}",
                                    slugify(&chord, "shortcut")
                                ),
                                kind: SurfaceKind::Action,
                                subtype: "shortcut".to_owned(),
                                package: pkg.to_owned(),
                                file: rel.to_owned(),
                                line: toks[pair_start].line,
                                label: desc,
                                tag: None,
                                scope: Some("settings".to_owned()),
                                events: vec!["keydown".to_owned()],
                                chord: Some(chord),
                                explicit_label: Some(true),
                                selectors: None,
                                live_verified: None,
                                live_views: Vec::new(),
                            });
                        }
                    }
                }
            }
        }
    }

    // 4. Walk call sites: el(...), SegmentedBar(...), ToolTabBar(...), HardwareFader(...),
    //    openModal(...), openContextMenu(...), addEventListener(...)
    let mut i = 0usize;
    while i < toks.len() {
        let JsTokKind::Ident(fn_name) = &toks[i].kind else {
            i += 1;
            continue;
        };
        let is_method = i > 0 && matches!(toks[i - 1].kind, JsTokKind::Punct('.'));
        let is_decl =
            i > 0 && matches!(&toks[i - 1].kind, JsTokKind::Ident(kw) if kw == "function");

        if !is_method
            && !is_decl
            && fn_name == "el"
            && i + 1 < toks.len()
            && matches!(toks[i + 1].kind, JsTokKind::Punct('('))
            && let Some(close_paren) = find_matching(&toks, i + 1, '(', ')')
        {
            let args = split_top_level_commas(&toks, i + 2, close_paren);
            if let Some((a0_s, a0_e)) = args.first()
                && let JsVal::Static(tag) = eval_simple_js_expr(&toks, *a0_s, *a0_e)
            {
                let tag_lower = tag.to_ascii_lowercase();
                let props = args
                    .get(1)
                    .map(|(s, e)| parse_js_obj_props(&toks, *s, *e))
                    .unwrap_or_default();
                let child_label = args
                    .iter()
                    .skip(2)
                    .find_map(|(s, e)| extract_child_label(&toks, *s, *e));
                let fctx = JsFileCtx {
                    rel,
                    pkg,
                    scope_name: scope_name.as_deref(),
                };
                let mut sink = SurfaceSink {
                    views,
                    modals,
                    actions,
                };
                process_el_call(
                    &fctx,
                    toks[i].line,
                    &tag_lower,
                    &props,
                    child_label,
                    &mut sink,
                );
            }
        } else if !is_method
            && !is_decl
            && (fn_name == "SegmentedBar" || fn_name == "ToolTabBar")
            && i + 1 < toks.len()
            && matches!(toks[i + 1].kind, JsTokKind::Punct('('))
            && let Some(close_paren) = find_matching(&toks, i + 1, '(', ')')
        {
            let args = split_top_level_commas(&toks, i + 2, close_paren);
            if let Some((a0_s, a0_e)) = args.first() {
                let fctx = JsFileCtx {
                    rel,
                    pkg,
                    scope_name: scope_name.as_deref(),
                };
                let mut sink = SurfaceSink {
                    views,
                    modals,
                    actions,
                };
                extract_bar_component(
                    &toks,
                    *a0_s,
                    *a0_e,
                    &fctx,
                    toks[i].line,
                    fn_name == "ToolTabBar",
                    &mut sink,
                );
            }
        } else if !is_method
            && !is_decl
            && fn_name == "HardwareFader"
            && i + 1 < toks.len()
            && matches!(toks[i + 1].kind, JsTokKind::Punct('('))
            && let Some(close_paren) = find_matching(&toks, i + 1, '(', ')')
        {
            let args = split_top_level_commas(&toks, i + 2, close_paren);
            if let Some((a0_s, a0_e)) = args.first() {
                let props = parse_js_obj_props(&toks, *a0_s, *a0_e);
                let testid = props
                    .get("testId")
                    .and_then(JsVal::as_static)
                    .map(str::to_owned);
                let testid_prefix = match props.get("testId") {
                    Some(JsVal::DynamicPrefix(p)) if !p.is_empty() => Some(p.clone()),
                    _ => None,
                };
                let label = testid
                    .as_deref()
                    .or(testid_prefix.as_deref())
                    .unwrap_or("HardwareFader")
                    .to_owned();
                let slug = slugify(&label, "fader");
                actions.push(ActionEntry {
                    id: format!("action:control:{pkg}:{slug}"),
                    kind: SurfaceKind::Action,
                    subtype: "control".to_owned(),
                    package: pkg.to_owned(),
                    file: rel.to_owned(),
                    line: toks[i].line,
                    label,
                    tag: Some("input".to_owned()),
                    scope: scope_name.clone(),
                    events: vec!["change".to_owned(), "input".to_owned()],
                    chord: None,
                    explicit_label: Some(testid.is_some()),
                    selectors: Some(ElementSelectors {
                        testid,
                        testid_prefix,
                        ..Default::default()
                    }),
                    live_verified: None,
                    live_views: Vec::new(),
                });
            }
        } else if !is_method
            && !is_decl
            && fn_name == "openModal"
            && i + 1 < toks.len()
            && matches!(toks[i + 1].kind, JsTokKind::Punct('('))
            && let Some(close_paren) = find_matching(&toks, i + 1, '(', ')')
        {
            let args = split_top_level_commas(&toks, i + 2, close_paren);
            let mut title = "Modal".to_owned();
            let mut body_testid: Option<String> = None;
            let mut subtype = "modal".to_owned();
            if let Some((a0_s, a0_e)) = args.first() {
                if matches!(toks[*a0_s].kind, JsTokKind::Punct('{')) {
                    let props = parse_js_obj_props(&toks, *a0_s, *a0_e);
                    if let Some(t) = props.get("title") {
                        match t {
                            JsVal::Static(st) => title = st.clone(),
                            JsVal::DynamicPrefix(p) if !p.is_empty() => {
                                title = p.trim_end_matches([' ', '·', '(', ':']).to_owned();
                            }
                            _ => {}
                        }
                    }
                    if let Some(tid) = props
                        .get("testId")
                        .or_else(|| props.get("data-testid"))
                        .and_then(JsVal::as_static)
                    {
                        body_testid = Some(tid.to_owned());
                    }
                    if props.get("variant").and_then(JsVal::as_static) == Some("sheet")
                        || body_testid.as_deref().is_some_and(|t| t.contains("sheet"))
                    {
                        subtype = "sheet".to_owned();
                    }
                } else {
                    match eval_simple_js_expr(&toks, *a0_s, *a0_e) {
                        JsVal::Static(st) => title = st,
                        JsVal::DynamicPrefix(p) if !p.is_empty() => title = p,
                        _ => {}
                    }
                    if let Some((b_s, b_e)) = args.get(1) {
                        let props = parse_js_obj_props(&toks, *b_s, *b_e);
                        body_testid = props
                            .get("testId")
                            .or_else(|| props.get("data-testid"))
                            .and_then(JsVal::as_static)
                            .map(str::to_owned);
                    }
                }
            }
            let slug_src = body_testid.as_deref().unwrap_or(&title);
            modals.push(ModalEntry {
                id: format!("modal:{subtype}:{pkg}:{}", slugify(slug_src, &subtype)),
                kind: SurfaceKind::Modal,
                subtype,
                package: pkg.to_owned(),
                file: rel.to_owned(),
                line: toks[i].line,
                label: title,
                tag: "openModal".to_owned(),
                scope: scope_name.clone(),
                explicit_label: Some(true),
                selectors: body_testid.map(|tid| ElementSelectors {
                    testid: Some(tid),
                    role: Some("dialog".to_owned()),
                    ..Default::default()
                }),
                live_verified: None,
                live_views: Vec::new(),
            });
        } else if !is_method
            && !is_decl
            && fn_name == "openContextMenu"
            && i + 1 < toks.len()
            && matches!(toks[i + 1].kind, JsTokKind::Punct('('))
            && let Some(close_paren) = find_matching(&toks, i + 1, '(', ')')
            && rel != "web/src/menu.js"
        {
            let args = split_top_level_commas(&toks, i + 2, close_paren);
            if let Some((a1_s, a1_e)) = args.get(1)
                && matches!(toks[*a1_s].kind, JsTokKind::Punct('['))
                && let Some(arr_end) = find_matching(&toks, *a1_s, '[', ']')
            {
                let items = split_top_level_commas(&toks, *a1_s + 1, arr_end.min(*a1_e));
                for (is, ie) in items {
                    let props = parse_js_obj_props(&toks, is, ie);
                    if let Some(lbl) = props.get("label").and_then(JsVal::as_static) {
                        let shortcut = props
                            .get("shortcut")
                            .and_then(JsVal::as_static)
                            .map(str::to_owned);
                        actions.push(ActionEntry {
                            id: format!("action:control:{pkg}:ctx-{}", slugify(lbl, "menuitem")),
                            kind: SurfaceKind::Action,
                            subtype: "control".to_owned(),
                            package: pkg.to_owned(),
                            file: rel.to_owned(),
                            line: toks[is].line,
                            label: lbl.to_owned(),
                            tag: Some("button".to_owned()),
                            scope: scope_name.clone(),
                            events: vec!["click".to_owned()],
                            chord: shortcut,
                            explicit_label: Some(true),
                            selectors: Some(ElementSelectors {
                                role: Some("menuitem".to_owned()),
                                ..Default::default()
                            }),
                            live_verified: None,
                            live_views: Vec::new(),
                        });
                    }
                }
            }
        } else if is_method
            && fn_name == "addEventListener"
            && i + 1 < toks.len()
            && matches!(toks[i + 1].kind, JsTokKind::Punct('('))
            && let Some(close_paren) = find_matching(&toks, i + 1, '(', ')')
        {
            let args = split_top_level_commas(&toks, i + 2, close_paren);
            if let Some((a0_s, a0_e)) = args.first()
                && let JsVal::Static(ev_name) = eval_simple_js_expr(&toks, *a0_s, *a0_e)
                && matches!(
                    ev_name.as_str(),
                    "click"
                        | "dblclick"
                        | "change"
                        | "input"
                        | "submit"
                        | "keydown"
                        | "keyup"
                        | "pointerdown"
                        | "drop"
                )
            {
                let target = if i >= 2
                    && let JsTokKind::Ident(t) = &toks[i - 2].kind
                {
                    t.clone()
                } else {
                    "element".to_owned()
                };
                if !matches!(target.as_str(), "img" | "cImg" | "link") {
                    actions.push(ActionEntry {
                        id: format!(
                            "action:event_binding:{pkg}:{}-{}",
                            slugify(&target, "target"),
                            ev_name
                        ),
                        kind: SurfaceKind::Action,
                        subtype: "event_binding".to_owned(),
                        package: pkg.to_owned(),
                        file: rel.to_owned(),
                        line: toks[i].line,
                        label: format!("{target}.{ev_name}"),
                        tag: None,
                        scope: scope_name.clone(),
                        events: vec![ev_name],
                        chord: None,
                        explicit_label: Some(false),
                        selectors: None,
                        live_verified: None,
                        live_views: Vec::new(),
                    });
                }
            }
        }
        i += 1;
    }
}

struct SurfaceSink<'a> {
    views: &'a mut Vec<ViewEntry>,
    modals: &'a mut Vec<ModalEntry>,
    actions: &'a mut Vec<ActionEntry>,
}

fn process_el_call(
    fctx: &JsFileCtx<'_>,
    line: usize,
    tag_lower: &str,
    props: &BTreeMap<String, JsVal>,
    child_label: Option<String>,
    sink: &mut SurfaceSink<'_>,
) {
    let views = &mut *sink.views;
    let modals = &mut *sink.modals;
    let actions = &mut *sink.actions;
    let rel = fctx.rel;
    let pkg = fctx.pkg;
    let scope_name = fctx.scope_name;
    let id = props
        .get("id")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let (testid, testid_prefix) = match props.get("data-testid") {
        Some(JsVal::Static(s)) if !s.is_empty() => (Some(s.clone()), None),
        Some(JsVal::DynamicPrefix(p)) if !p.is_empty() => (None, Some(p.clone())),
        _ => (None, None),
    };
    let role = props
        .get("role")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let aria_label = props
        .get("aria-label")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let title = props
        .get("title")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let placeholder = props
        .get("placeholder")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let name_attr = props
        .get("name")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let href = props
        .get("href")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let classes: Vec<String> = props
        .get("class")
        .or_else(|| props.get("className"))
        .and_then(JsVal::as_static)
        .map(|c| {
            let mut v: Vec<String> = c.split_whitespace().map(str::to_owned).collect();
            v.sort();
            v.dedup();
            v
        })
        .unwrap_or_default();

    let sel = ElementSelectors {
        id: id.clone(),
        testid: testid.clone(),
        testid_prefix: testid_prefix.clone(),
        role: role.clone(),
        aria_label: aria_label.clone(),
        title: title.clone(),
        placeholder: placeholder.clone(),
        name: name_attr,
        href,
        classes,
    };

    // Modals/dialogs/menus (skip generic openModal wrapper inside web/src/dom.js)
    let is_modal = rel != "web/src/dom.js"
        && (tag_lower == "dialog"
            || matches!(role.as_deref(), Some("dialog" | "alertdialog" | "menu")));
    if is_modal {
        let subtype = if role.as_deref() == Some("menu") {
            "menu"
        } else if testid.as_deref().is_some_and(|t| t.contains("sheet")) {
            "sheet"
        } else {
            "dialog"
        };
        let label = aria_label
            .clone()
            .or_else(|| testid.clone())
            .or_else(|| id.clone())
            .unwrap_or_else(|| subtype.to_owned());
        let slug_src = testid
            .as_deref()
            .or(id.as_deref())
            .unwrap_or(label.as_str());
        modals.push(ModalEntry {
            id: format!("modal:{subtype}:{pkg}:{}", slugify(slug_src, subtype)),
            kind: SurfaceKind::Modal,
            subtype: subtype.to_owned(),
            package: pkg.to_owned(),
            file: rel.to_owned(),
            line,
            label,
            tag: tag_lower.to_owned(),
            scope: scope_name.map(str::to_owned),
            explicit_label: Some(true),
            selectors: if sel.is_empty() {
                None
            } else {
                Some(sel.clone())
            },
            live_verified: None,
            live_views: Vec::new(),
        });
    }

    // View surfaces (`view-*`, `loupe-detail-view`, `compare-view`, `*-contact-grid`)
    if let Some(tid) = testid.as_deref()
        && (tid.starts_with("view-")
            || tid == "loupe-detail-view"
            || tid == "compare-view"
            || tid == "agent-sheet")
    {
        if tid == "agent-sheet" {
            modals.push(ModalEntry {
                id: format!("modal:sheet:{pkg}:agent-sheet"),
                kind: SurfaceKind::Modal,
                subtype: "sheet".to_owned(),
                package: pkg.to_owned(),
                file: rel.to_owned(),
                line,
                label: "AI Workflows Sheet".to_owned(),
                tag: tag_lower.to_owned(),
                scope: scope_name.map(str::to_owned),
                explicit_label: Some(true),
                selectors: if sel.is_empty() {
                    None
                } else {
                    Some(sel.clone())
                },
                live_verified: None,
                live_views: Vec::new(),
            });
        } else {
            let vname = tid.strip_prefix("view-").unwrap_or(tid);
            views.push(ViewEntry {
                id: format!("view:surface:{pkg}:{}", slugify(tid, vname)),
                kind: SurfaceKind::View,
                subtype: "surface".to_owned(),
                package: pkg.to_owned(),
                file: rel.to_owned(),
                line,
                label: format!("Surface {vname}"),
                name: vname.to_owned(),
                scope: scope_name.map(str::to_owned),
                tabs: Vec::new(),
                selectors: if sel.is_empty() {
                    None
                } else {
                    Some(sel.clone())
                },
                live_verified: None,
                live_views: Vec::new(),
            });
        }
    }

    // Interactive controls
    let mut events: Vec<String> = Vec::new();
    for key in props.keys() {
        if let Some(ev) = key.strip_prefix("on")
            && !ev.is_empty()
            && key.chars().nth(2).is_some_and(|c| c.is_ascii_uppercase())
        {
            events.push(ev.to_ascii_lowercase());
        }
    }
    events.sort();
    events.dedup();

    let is_interactive_tag = matches!(
        tag_lower,
        "button" | "input" | "select" | "textarea" | "form" | "details" | "summary" | "canvas"
    ) || (tag_lower == "a" && (sel.href.is_some() || role.is_some()));
    let is_interactive_role = matches!(
        role.as_deref(),
        Some(
            "button"
                | "tab"
                | "menuitem"
                | "menuitemcheckbox"
                | "menuitemradio"
                | "switch"
                | "checkbox"
                | "slider"
                | "combobox"
                | "link"
        )
    );
    let is_draggable = matches!(props.get("draggable"), Some(JsVal::Bool(true)));
    if !(is_interactive_tag || is_interactive_role || !events.is_empty() || is_draggable) {
        return;
    }

    if events.is_empty() {
        match tag_lower {
            "input" | "select" | "textarea" => events.push("change".to_owned()),
            "form" => events.push("submit".to_owned()),
            _ => events.push("click".to_owned()),
        }
    }

    let explicit_label = aria_label
        .as_deref()
        .or(title.as_deref())
        .or(placeholder.as_deref())
        .or(child_label.as_deref())
        .is_some();
    let label = aria_label
        .or(title)
        .or(placeholder)
        .or(child_label)
        .or_else(|| testid.clone())
        .or_else(|| testid_prefix.clone())
        .or_else(|| id.clone())
        .unwrap_or_else(|| tag_lower.to_owned());

    let slug_src = testid
        .as_deref()
        .or(testid_prefix.as_deref())
        .or(id.as_deref())
        .unwrap_or(label.as_str());
    actions.push(ActionEntry {
        id: format!("action:control:{pkg}:{}", slugify(slug_src, tag_lower)),
        kind: SurfaceKind::Action,
        subtype: "control".to_owned(),
        package: pkg.to_owned(),
        file: rel.to_owned(),
        line,
        label,
        tag: Some(tag_lower.to_owned()),
        scope: scope_name.map(str::to_owned),
        events,
        chord: None,
        explicit_label: Some(explicit_label),
        selectors: if sel.is_empty() { None } else { Some(sel) },
        live_verified: None,
        live_views: Vec::new(),
    });
}

fn find_named_array_range(toks: &[JsTok], name: &str) -> Option<(usize, usize)> {
    for idx in 0..toks.len().saturating_sub(3) {
        if let JsTokKind::Ident(kw) = &toks[idx].kind
            && (kw == "const" || kw == "let" || kw == "var")
            && let JsTokKind::Ident(var_name) = &toks[idx + 1].kind
            && var_name == name
            && matches!(toks[idx + 2].kind, JsTokKind::Punct('='))
            && matches!(toks[idx + 3].kind, JsTokKind::Punct('['))
            && let Some(arr_end) = find_matching(toks, idx + 3, '[', ']')
        {
            return Some((idx + 3, arr_end));
        }
    }
    None
}

fn extract_bar_item_objects(
    toks: &[JsTok],
    arr_start: usize,
    arr_end: usize,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut idx = arr_start + 1;
    while idx < arr_end {
        if matches!(toks[idx].kind, JsTokKind::Punct('{'))
            && let Some(obj_end) = find_matching(toks, idx, '{', '}')
            && obj_end < arr_end
        {
            out.push((idx, obj_end + 1));
            idx = obj_end + 1;
            continue;
        }
        idx += 1;
    }
    out
}

fn extract_bar_component(
    toks: &[JsTok],
    start: usize,
    end: usize,
    fctx: &JsFileCtx<'_>,
    line: usize,
    is_tool_tab_bar: bool,
    sink: &mut SurfaceSink<'_>,
) {
    let views = &mut *sink.views;
    let actions = &mut *sink.actions;
    let rel = fctx.rel;
    let pkg = fctx.pkg;
    let scope_name = fctx.scope_name;
    let props = parse_js_obj_props(toks, start, end);
    let role = props
        .get("role")
        .and_then(JsVal::as_static)
        .unwrap_or(if is_tool_tab_bar { "tablist" } else { "group" });
    let bar_testid = props
        .get("testId")
        .and_then(JsVal::as_static)
        .map(str::to_owned);
    let aria_label = props
        .get("ariaLabel")
        .and_then(JsVal::as_static)
        .map(str::to_owned);

    let mut item_tabs = Vec::new();
    // Locate `items: [ ... ]` or `items: VAR_NAME` inside the options object
    let mut item_objs = Vec::new();
    for idx in start..end {
        if let JsTokKind::Ident(k) = &toks[idx].kind
            && k == "items"
            && idx + 2 < end
            && matches!(toks[idx + 1].kind, JsTokKind::Punct(':'))
        {
            if matches!(toks[idx + 2].kind, JsTokKind::Punct('['))
                && let Some(arr_end) = find_matching(toks, idx + 2, '[', ']')
            {
                item_objs = extract_bar_item_objects(toks, idx + 2, arr_end.min(end));
            } else if let JsTokKind::Ident(var_name) = &toks[idx + 2].kind
                && let Some((arr_s, arr_e)) = find_named_array_range(toks, var_name)
            {
                item_objs = extract_bar_item_objects(toks, arr_s, arr_e);
            }
            break;
        }
    }

    for (is, ie) in item_objs {
        let iprops = parse_js_obj_props(toks, is, ie);
        let Some(item_id) = iprops.get("id").and_then(JsVal::as_static) else {
            continue;
        };
        let item_label = match iprops.get("label") {
            Some(JsVal::Static(s)) if !s.is_empty() => s.clone(),
            Some(JsVal::DynamicPrefix(p)) if !p.is_empty() => p.clone(),
            _ => item_id.to_owned(),
        };
        let item_testid = iprops
            .get("testId")
            .and_then(JsVal::as_static)
            .map(str::to_owned);
        let item_title = iprops
            .get("title")
            .and_then(JsVal::as_static)
            .map(str::to_owned);
        item_tabs.push(item_id.to_owned());

        let sel = ElementSelectors {
            testid: item_testid.clone(),
            title: item_title,
            role: if role == "tablist" {
                Some("tab".to_owned())
            } else {
                Some("button".to_owned())
            },
            ..Default::default()
        };
        if role == "tablist" {
            let slug_src = item_testid.as_deref().unwrap_or(item_id);
            views.push(ViewEntry {
                id: format!("view:tab:{pkg}:{}", slugify(slug_src, item_id)),
                kind: SurfaceKind::View,
                subtype: "tab".to_owned(),
                package: pkg.to_owned(),
                file: rel.to_owned(),
                line: toks[is].line,
                label: item_label,
                name: item_id.to_owned(),
                scope: scope_name.map(str::to_owned),
                tabs: Vec::new(),
                selectors: Some(sel),
                live_verified: None,
                live_views: Vec::new(),
            });
        } else {
            let slug_src = item_testid.as_deref().unwrap_or(item_id);
            actions.push(ActionEntry {
                id: format!("action:control:{pkg}:{}", slugify(slug_src, item_id)),
                kind: SurfaceKind::Action,
                subtype: "control".to_owned(),
                package: pkg.to_owned(),
                file: rel.to_owned(),
                line: toks[is].line,
                label: item_label,
                tag: Some("button".to_owned()),
                scope: scope_name.map(str::to_owned),
                events: vec!["click".to_owned()],
                chord: None,
                explicit_label: Some(true),
                selectors: Some(sel),
                live_verified: None,
                live_views: Vec::new(),
            });
        }
    }

    if role == "tablist" {
        let bar_name = bar_testid
            .as_deref()
            .or(aria_label.as_deref())
            .unwrap_or("tablist");
        views.push(ViewEntry {
            id: format!("view:tab_bar:{pkg}:{}", slugify(bar_name, "tablist")),
            kind: SurfaceKind::View,
            subtype: "tab_bar".to_owned(),
            package: pkg.to_owned(),
            file: rel.to_owned(),
            line,
            label: aria_label.clone().unwrap_or_else(|| bar_name.to_owned()),
            name: bar_name.to_owned(),
            scope: scope_name.map(str::to_owned),
            tabs: item_tabs,
            selectors: Some(ElementSelectors {
                testid: bar_testid,
                role: Some("tablist".to_owned()),
                aria_label,
                ..Default::default()
            }),
            live_verified: None,
            live_views: Vec::new(),
        });
    }
}

// ---------------------------------------------------------------------------
// Rust Server & Desktop endpoint extraction
// ---------------------------------------------------------------------------

fn mask_rust_comments_and_strings(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            out.push_str("  ");
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                } else if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                } else {
                    out.push(' ');
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literals r"...", r#"..."#, br#"..."#
        let raw_start = if bytes[i] == b'r'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            Some(i + 1)
        } else if bytes[i] == b'b'
            && i + 1 < n
            && bytes[i + 1] == b'r'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let mut hashes = 0usize;
            while j < n && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < n && bytes[j] == b'"' {
                while i <= j {
                    out.push(' ');
                    i += 1;
                }
                while i < n {
                    if bytes[i] == b'"' {
                        let mut k = 0usize;
                        while k < hashes && i + 1 + k < n && bytes[i + 1 + k] == b'#' {
                            k += 1;
                        }
                        if k == hashes {
                            for _ in 0..=hashes {
                                out.push(' ');
                                i += 1;
                            }
                            break;
                        }
                    }
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                    i += 1;
                }
                continue;
            }
        }
        // Normal string literal
        if bytes[i] == b'"' {
            out.push(' ');
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    out.push(' ');
                    if bytes[i + 1] == b'\n' {
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(' ');
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i += 1;
            }
            continue;
        }
        // Char literal (avoid lifetimes like `'a`)
        if bytes[i] == b'\'' {
            if i + 2 < n && bytes[i + 1] == b'\\' {
                out.push_str("  ");
                i += 2;
                while i < n && bytes[i] != b'\'' && bytes[i] != b'\n' {
                    out.push(' ');
                    i += 1;
                }
                if i < n && bytes[i] == b'\'' {
                    out.push(' ');
                    i += 1;
                }
                continue;
            }
            if i + 2 < n && bytes[i + 2] == b'\'' {
                out.push_str("   ");
                i += 3;
                continue;
            }
        }
        let ch = src[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn split_rust_prod_and_tests(src: &str) -> (String, Option<String>) {
    let raw_lines: Vec<&str> = src.lines().collect();
    let masked = mask_rust_comments_and_strings(src);
    let masked_lines: Vec<&str> = masked.lines().collect();
    let mut prod_lines = Vec::with_capacity(raw_lines.len());
    let mut test_lines = Vec::new();
    let mut in_cfg_test = false;
    let mut cfg_pending = false;
    let mut brace_depth = 0i32;

    for (idx, mline) in masked_lines.iter().enumerate() {
        let raw = raw_lines.get(idx).copied().unwrap_or("");
        let mtrim = mline.trim();
        if !in_cfg_test {
            if let Some(attr_idx) = mtrim.find("#[cfg(test)]") {
                let after = &mtrim[attr_idx + "#[cfg(test)]".len()..];
                let opens = after.bytes().filter(|&b| b == b'{').count() as i32;
                let closes = after.bytes().filter(|&b| b == b'}').count() as i32;
                if opens > 0 {
                    brace_depth = opens - closes;
                    if brace_depth > 0 {
                        in_cfg_test = true;
                    }
                } else if !after.trim_end().ends_with(';') {
                    cfg_pending = true;
                }
                prod_lines.push("");
                test_lines.push(raw);
                continue;
            }
            if cfg_pending {
                let opens = mtrim.bytes().filter(|&b| b == b'{').count() as i32;
                let closes = mtrim.bytes().filter(|&b| b == b'}').count() as i32;
                if opens > 0 {
                    in_cfg_test = true;
                    cfg_pending = false;
                    brace_depth = opens - closes;
                } else if mtrim.ends_with(';') {
                    cfg_pending = false;
                }
                prod_lines.push("");
                test_lines.push(raw);
                if in_cfg_test && brace_depth <= 0 {
                    in_cfg_test = false;
                }
                continue;
            }
            prod_lines.push(raw);
        } else {
            let opens = mtrim.bytes().filter(|&b| b == b'{').count() as i32;
            let closes = mtrim.bytes().filter(|&b| b == b'}').count() as i32;
            brace_depth += opens - closes;
            prod_lines.push("");
            test_lines.push(raw);
            if brace_depth <= 0 {
                in_cfg_test = false;
            }
        }
    }

    let test_block = if test_lines.is_empty() {
        None
    } else {
        Some(test_lines.join("\n"))
    };
    (prod_lines.join("\n"), test_block)
}

fn extract_rust_test_blocks(src: &str) -> Option<String> {
    let (_, tests) = split_rust_prod_and_tests(src);
    tests
}

fn extract_quoted_api_literals(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel_idx) = text[pos..].find("\"/api/") {
        let start = pos + rel_idx + 1;
        if let Some(end_rel) = text[start..].find('"') {
            out.push(text[start..start + end_rel].to_owned());
            pos = start + end_rel + 1;
        } else {
            break;
        }
    }
    out
}

fn extract_server_rust_endpoints(
    rel: &str,
    pkg: &str,
    src: &str,
    endpoints: &mut Vec<EndpointEntry>,
) {
    let (prod, _) = split_rust_prod_and_tests(src);
    let mut pos = 0usize;
    while let Some(rel_idx) = prod[pos..].find("(ApiMethod::") {
        let arm_start = pos + rel_idx;
        let start_line = prod[..arm_start].bytes().filter(|&b| b == b'\n').count() + 1;
        let Some(arrow_rel) = prod[arm_start..].find("=>") else {
            pos = arm_start + "(ApiMethod::".len();
            continue;
        };
        let lhs = &prod[arm_start..arm_start + arrow_rel];
        // Guard against crossing an unrelated block if `=>` is far away
        if lhs.len() > 600 {
            pos = arm_start + "(ApiMethod::".len();
            continue;
        }
        let rhs_start = arm_start + arrow_rel + 2;
        let max_rhs_end = prod.floor_char_boundary((rhs_start + 200).min(prod.len()));
        let mut rhs = &prod[rhs_start..max_rhs_end];
        if let Some(next_arm) = rhs.find("(ApiMethod::") {
            rhs = &rhs[..next_arm];
        }
        let handler = extract_handler_name(rhs);

        // Split multi-pattern match arms `(ApiMethod::Get, "/a") | (ApiMethod::Get, "/b")`
        let lhs_has_if = lhs.contains(" if ");
        for pat in lhs.split('|') {
            let pat = pat.trim();
            let Some(method) = parse_api_method_in_pat(pat) else {
                continue;
            };
            let quoted = extract_quoted_api_literals(pat);
            if !quoted.is_empty() && !pat.contains(" if ") && !lhs_has_if {
                for path in quoted {
                    endpoints.push(make_http_endpoint(
                        rel,
                        pkg,
                        start_line,
                        method,
                        &path,
                        handler.clone(),
                        false,
                    ));
                }
                continue;
            }

            // Guarded dynamic routes
            if pat.contains(" if ") || lhs_has_if {
                let guard = lhs;
                if guard.contains("\"/api/media/\"") {
                    for media_path in [
                        "/api/media/detail/{asset_id}",
                        "/api/media/thumb/{asset_id}",
                        "/api/media/preview/{asset_id}",
                        "/api/media/full/{asset_id}",
                    ] {
                        endpoints.push(make_http_endpoint(
                            rel,
                            pkg,
                            start_line,
                            method,
                            media_path,
                            Some("handle_media_request".to_owned()),
                            true,
                        ));
                    }
                } else if guard.contains("\"/api/transfers/\"") && guard.contains("\"/cancel\"") {
                    endpoints.push(make_http_endpoint(
                        rel,
                        pkg,
                        start_line,
                        method,
                        "/api/transfers/{id}/cancel",
                        handler.clone(),
                        true,
                    ));
                } else if guard.contains("\"/api/library/link-suggestions/\"") {
                    for suffix in ["confirm", "reject"] {
                        if guard.contains(suffix) {
                            endpoints.push(make_http_endpoint(
                                rel,
                                pkg,
                                start_line,
                                method,
                                &format!("/api/library/link-suggestions/{{id}}/{suffix}"),
                                handler.clone(),
                                true,
                            ));
                        }
                    }
                } else if guard.contains("\"/api/io/watchers/\"") && guard.contains("/enable") {
                    for suffix in ["enable", "disable", "run-once"] {
                        endpoints.push(make_http_endpoint(
                            rel,
                            pkg,
                            start_line,
                            method,
                            &format!("/api/io/watchers/{{id}}/{suffix}"),
                            handler.clone(),
                            true,
                        ));
                    }
                } else if guard.contains("\"/api/proposals/\"") {
                    if guard.contains("\"/diff\"") {
                        endpoints.push(make_http_endpoint(
                            rel,
                            pkg,
                            start_line,
                            method,
                            "/api/proposals/{id}/diff",
                            handler.clone(),
                            true,
                        ));
                    } else if guard.contains("\"/accept\"") {
                        endpoints.push(make_http_endpoint(
                            rel,
                            pkg,
                            start_line,
                            method,
                            "/api/proposals/{id}/accept",
                            handler.clone(),
                            true,
                        ));
                    } else if guard.contains("\"/discard\"") {
                        endpoints.push(make_http_endpoint(
                            rel,
                            pkg,
                            start_line,
                            method,
                            "/api/proposals/{id}/discard",
                            handler.clone(),
                            true,
                        ));
                    } else {
                        endpoints.push(make_http_endpoint(
                            rel,
                            pkg,
                            start_line,
                            method,
                            "/api/proposals/{id}",
                            handler.clone(),
                            true,
                        ));
                    }
                } else if guard.contains("\"/api/runs/\"") && guard.contains("\"/oracle/\"") {
                    endpoints.push(make_http_endpoint(
                        rel,
                        pkg,
                        start_line,
                        method,
                        "/api/runs/{id}/oracle/{idx}",
                        handler.clone(),
                        true,
                    ));
                } else if guard.contains("\"/api/runs/\"") && guard.contains("\"/cancel\"") {
                    endpoints.push(make_http_endpoint(
                        rel,
                        pkg,
                        start_line,
                        method,
                        "/api/runs/{id}/cancel",
                        handler.clone(),
                        true,
                    ));
                } else if guard.contains("\"/api/workspace/docs/\"") {
                    endpoints.push(make_http_endpoint(
                        rel,
                        pkg,
                        start_line,
                        method,
                        "/api/workspace/docs/{namespace}/{doc_id}",
                        handler.clone(),
                        true,
                    ));
                } else if guard.contains("\"/api/catalog/variants/\"") {
                    endpoints.push(make_http_endpoint(
                        rel,
                        pkg,
                        start_line,
                        method,
                        "/api/catalog/variants/{asset_id}/{variant_id}",
                        handler.clone(),
                        true,
                    ));
                } else if let Some(prefix) = quoted.first() {
                    let clean_pref = prefix.trim_end_matches('/');
                    endpoints.push(make_http_endpoint(
                        rel,
                        pkg,
                        start_line,
                        method,
                        &format!("{clean_pref}/{{id}}"),
                        handler.clone(),
                        true,
                    ));
                }
            }
        }
        pos = rhs_start;
    }
}

fn parse_api_method_in_pat(pat: &str) -> Option<&'static str> {
    if pat.contains("ApiMethod::Get") {
        Some("GET")
    } else if pat.contains("ApiMethod::Post") {
        Some("POST")
    } else if pat.contains("ApiMethod::Put") {
        Some("PUT")
    } else if pat.contains("ApiMethod::Patch") {
        Some("PATCH")
    } else if pat.contains("ApiMethod::Delete") {
        Some("DELETE")
    } else if pat.contains("ApiMethod::Head") {
        Some("HEAD")
    } else {
        None
    }
}

fn extract_handler_name(rhs: &str) -> Option<String> {
    let idx = rhs.find("handle_")?;
    let rest = &rhs[idx..];
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(rest.len());
    Some(rest[..end].to_owned())
}

fn make_http_endpoint(
    rel: &str,
    pkg: &str,
    line: usize,
    method: &str,
    path: &str,
    handler: Option<String>,
    dynamic_path: bool,
) -> EndpointEntry {
    EndpointEntry {
        id: format!("endpoint:http:{pkg}:{method}:{path}"),
        kind: SurfaceKind::Endpoint,
        subtype: "http".to_owned(),
        package: pkg.to_owned(),
        file: rel.to_owned(),
        line,
        label: format!("{method} {path}"),
        method: method.to_owned(),
        path: path.to_owned(),
        handler,
        dynamic_path: if dynamic_path { Some(true) } else { None },
    }
}

fn extract_harness_sse_endpoint(
    rel: &str,
    pkg: &str,
    src: &str,
    endpoints: &mut Vec<EndpointEntry>,
) {
    for (idx, line) in src.lines().enumerate() {
        if line.contains("\"/api/events\"") {
            endpoints.push(EndpointEntry {
                id: format!("endpoint:sse:{pkg}:GET:/api/events"),
                kind: SurfaceKind::Endpoint,
                subtype: "sse".to_owned(),
                package: pkg.to_owned(),
                file: rel.to_owned(),
                line: idx + 1,
                label: "SSE GET /api/events".to_owned(),
                method: "GET".to_owned(),
                path: "/api/events".to_owned(),
                handler: Some("ui_e2e_harness_sse".to_owned()),
                dynamic_path: None,
            });
            break;
        }
    }
}

fn extract_desktop_rust_endpoints(
    rel: &str,
    pkg: &str,
    src: &str,
    endpoints: &mut Vec<EndpointEntry>,
) {
    let (prod, _) = split_rust_prod_and_tests(src);
    let lines: Vec<&str> = prod.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == "#[tauri::command]" {
            for (j, next_line) in lines
                .iter()
                .enumerate()
                .take(lines.len().min(idx + 6))
                .skip(idx + 1)
            {
                let l = next_line.trim();
                if let Some(rest) = l.split("fn ").nth(1) {
                    let fn_name = rest
                        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    if !fn_name.is_empty() {
                        endpoints.push(EndpointEntry {
                            id: format!("endpoint:tauri_ipc:{pkg}:{fn_name}"),
                            kind: SurfaceKind::Endpoint,
                            subtype: "tauri_ipc".to_owned(),
                            package: pkg.to_owned(),
                            file: rel.to_owned(),
                            line: j + 1,
                            label: format!("IPC {fn_name}"),
                            method: "IPC".to_owned(),
                            path: format!("tauri://{fn_name}"),
                            handler: Some(fn_name),
                            dynamic_path: None,
                        });
                    }
                    break;
                }
            }
        } else if trimmed.contains("register_asynchronous_uri_scheme_protocol(\"mud\"") {
            endpoints.push(EndpointEntry {
                id: format!("endpoint:tauri_protocol:{pkg}:GET:mud://localhost/api/media/*"),
                kind: SurfaceKind::Endpoint,
                subtype: "tauri_protocol".to_owned(),
                package: pkg.to_owned(),
                file: rel.to_owned(),
                line: idx + 1,
                label: "GET mud://localhost/api/media/*".to_owned(),
                method: "GET".to_owned(),
                path: "mud://localhost/api/media/*".to_owned(),
                handler: Some("mud_protocol_handler".to_owned()),
                dynamic_path: Some(true),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Deduplication & deterministic sorting
// ---------------------------------------------------------------------------

fn dedup_views(items: &mut Vec<ViewEntry>) {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    for item in items.drain(..) {
        if let Some(&idx) = seen.get(&item.id) {
            let prev: &mut ViewEntry = &mut out[idx];
            if prev.selectors.is_none() && item.selectors.is_some() {
                prev.selectors = item.selectors;
            }
            if prev.tabs.is_empty() && !item.tabs.is_empty() {
                prev.tabs = item.tabs;
            }
        } else {
            seen.insert(item.id.clone(), out.len());
            out.push(item);
        }
    }
    *items = out;
}

fn dedup_modals(items: &mut Vec<ModalEntry>) {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    for item in items.drain(..) {
        if let Some(&idx) = seen.get(&item.id) {
            let prev: &mut ModalEntry = &mut out[idx];
            if prev.selectors.is_none() && item.selectors.is_some() {
                prev.selectors = item.selectors;
            }
        } else {
            seen.insert(item.id.clone(), out.len());
            out.push(item);
        }
    }
    *items = out;
}

fn dedup_endpoints(items: &mut Vec<EndpointEntry>) {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    for item in items.drain(..) {
        if !seen.contains_key(&item.id) {
            seen.insert(item.id.clone(), out.len());
            out.push(item);
        }
    }
    *items = out;
}

fn sort_actions(items: &mut [ActionEntry]) {
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn disambiguate_views(mut items: Vec<ViewEntry>) -> Vec<ViewEntry> {
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for it in &mut items {
        let c = counts.entry(it.id.clone()).or_insert(0);
        *c += 1;
        if *c > 1 {
            it.id = format!("{}#{}", it.id, *c);
        }
    }
    items
}

fn disambiguate_modals(mut items: Vec<ModalEntry>) -> Vec<ModalEntry> {
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for it in &mut items {
        let c = counts.entry(it.id.clone()).or_insert(0);
        *c += 1;
        if *c > 1 {
            it.id = format!("{}#{}", it.id, *c);
        }
    }
    items
}

fn disambiguate_endpoints(mut items: Vec<EndpointEntry>) -> Vec<EndpointEntry> {
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for it in &mut items {
        let c = counts.entry(it.id.clone()).or_insert(0);
        *c += 1;
        if *c > 1 {
            it.id = format!("{}#{}", it.id, *c);
        }
    }
    items
}

fn disambiguate_actions(mut items: Vec<ActionEntry>) -> Vec<ActionEntry> {
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for it in &mut items {
        let c = counts.entry(it.id.clone()).or_insert(0);
        *c += 1;
        if *c > 1 {
            it.id = format!("{}#{}", it.id, *c);
        }
    }
    items
}

// ---------------------------------------------------------------------------
// Direct test-coverage discovery and evaluation
// ---------------------------------------------------------------------------

fn discover_test_files(
    root: &Path,
    inline_rust_tests: &[InlineRustTestBlock],
) -> Vec<IndexedTestFile> {
    let mut out = Vec::new();

    let e2e = root.join("verifiers/test_ui_e2e.sh");
    if e2e.is_file()
        && let Ok(code) = fs::read_to_string(&e2e)
    {
        out.push(index_test_file(
            "verifiers/test_ui_e2e.sh",
            "web",
            CoverageTier::Cdp,
            code,
        ));
    }

    for test_dir in ["crates/mudroom-cli/tests", "crates/mudroom-ui-core/tests"] {
        let full_dir = root.join(test_dir);
        if full_dir.is_dir() {
            let mut files = Vec::new();
            walk_repo_files(root, &full_dir, &mut files);
            for rel in files {
                if rel.ends_with(".rs")
                    && let Ok(code) = fs::read_to_string(root.join(&rel))
                {
                    let pkg = infer_package(&rel);
                    out.push(index_test_file(
                        &rel,
                        &pkg,
                        CoverageTier::RustIntegration,
                        code,
                    ));
                }
            }
        }
    }

    for blk in inline_rust_tests {
        out.push(index_test_file(
            &format!("{}#cfg(test)", blk.rel_path),
            &blk.pkg,
            CoverageTier::RustUnit,
            blk.content.clone(),
        ));
    }

    out.sort_by(|a, b| a.display_path.cmp(&b.display_path));
    out
}

fn index_test_file(
    display_path: &str,
    pkg: &str,
    tier: CoverageTier,
    code: String,
) -> IndexedTestFile {
    let is_rust = tier != CoverageTier::Cdp;
    let literals = extract_string_literals(&code, is_rust);
    let mut path_literals = Vec::new();
    for lit in &literals {
        if lit.starts_with('/')
            || lit.starts_with("http://")
            || lit.starts_with("https://")
            || lit.starts_with("mud://")
        {
            path_literals.push(lit.clone());
        } else if let Some(idx) = lit.find("}/api/") {
            path_literals.push(lit[idx + 1..].to_owned());
        }
    }
    let methods = detect_http_methods(&code, &literals);
    IndexedTestFile {
        display_path: display_path.to_owned(),
        pkg: pkg.to_owned(),
        tier,
        code,
        literals,
        path_literals,
        methods,
    }
}

fn extract_string_literals(src: &str, is_rust: bool) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        let b = bytes[i];
        if is_rust && b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Handle Python triple-quoted strings in shell/CDP test scripts.
        if !is_rust
            && (b == b'"' || b == b'\'')
            && i + 2 < n
            && bytes[i + 1] == b
            && bytes[i + 2] == b
        {
            let quote = b;
            i += 3;
            let start = i;
            while i + 2 < n
                && !(bytes[i] == quote && bytes[i + 1] == quote && bytes[i + 2] == quote)
            {
                i += 1;
            }
            let inner = &src[start..src.floor_char_boundary(i.min(n))];
            if inner.len() <= 512 && !inner.is_empty() {
                out.insert(inner.to_owned());
            }
            for sub in extract_string_literals(inner, false) {
                out.insert(sub);
            }
            i = (i + 3).min(n);
            continue;
        }
        if b == b'"' || (!is_rust && b == b'\'') {
            let quote = b;
            i += 1;
            let mut buf = String::new();
            while i < n {
                let c = bytes[i];
                if c == quote {
                    i += 1;
                    break;
                }
                if c == b'\\' && i + 1 < n {
                    let next = src[i + 1..].chars().next().unwrap_or('\0');
                    match next {
                        'n' => buf.push('\n'),
                        't' => buf.push('\t'),
                        'r' => buf.push('\r'),
                        _ => buf.push(next),
                    }
                    i += 1 + next.len_utf8();
                    continue;
                }
                let ch = src[i..].chars().next().unwrap_or('\0');
                buf.push(ch);
                i += ch.len_utf8();
            }
            if !buf.is_empty() && buf.len() <= 512 {
                out.insert(buf);
            }
            continue;
        }
        i += 1;
    }
    out
}

fn detect_http_methods(code: &str, literals: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (needle, method) in [
        ("ApiMethod::Get", "GET"),
        ("ApiMethod::Post", "POST"),
        ("ApiMethod::Put", "PUT"),
        ("ApiMethod::Patch", "PATCH"),
        ("ApiMethod::Delete", "DELETE"),
        ("ApiMethod::Head", "HEAD"),
        (".get(", "GET"),
        ("post_json(", "POST"),
        ("put_json(", "PUT"),
        (".delete(", "DELETE"),
        ("urllib.request.urlopen", "GET"),
        ("EventSource", "GET"),
    ] {
        if code.contains(needle) {
            out.insert(method.to_owned());
        }
    }
    for lit in literals {
        let up = lit.trim().to_ascii_uppercase();
        if matches!(
            up.as_str(),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD"
        ) {
            out.insert(up);
        }
    }
    out
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn has_word(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let wlen = word.len();
    let step = word.chars().next().map_or(1, char::len_utf8);
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(word) {
        let idx = start + rel;
        let before_ok = idx == 0 || !is_word_char(bytes[idx - 1]);
        let after_idx = idx + wlen;
        let after_ok = after_idx >= bytes.len() || !is_word_char(bytes[after_idx]);
        if before_ok && after_ok {
            return true;
        }
        start = idx + step;
    }
    false
}

fn has_ident_token(haystack: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let tlen = token.len();
    let step = token.chars().next().map_or(1, char::len_utf8);
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(token) {
        let idx = start + rel;
        let before_ok = idx == 0 || !is_ident_char(bytes[idx - 1]);
        let after_idx = idx + tlen;
        let after_ok = after_idx >= bytes.len() || !is_ident_char(bytes[after_idx]);
        if before_ok && after_ok {
            return true;
        }
        start = idx + step;
    }
    false
}

fn has_prefix_token(haystack: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let step = prefix.chars().next().map_or(1, char::len_utf8);
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(prefix) {
        let idx = start + rel;
        if idx == 0 || !is_ident_char(bytes[idx - 1]) {
            return true;
        }
        start = idx + step;
    }
    false
}

fn match_selectors(tf: &IndexedTestFile, sel: Option<&ElementSelectors>) -> Option<String> {
    let sel = sel?;
    if let Some(tid) = sel.testid.as_deref()
        && !tid.is_empty()
        && (tf.literals.contains(tid) || has_ident_token(&tf.code, tid))
    {
        return Some(format!("testid:{tid}"));
    }
    if let Some(pref) = sel.testid_prefix.as_deref()
        && !pref.is_empty()
        && has_prefix_token(&tf.code, pref)
    {
        return Some(format!("testid_prefix:{pref}"));
    }
    if let Some(id) = sel.id.as_deref()
        && !id.is_empty()
        && (has_ident_token(&tf.code, &format!("#{id}")) || tf.literals.contains(id))
    {
        return Some(format!("id:#{id}"));
    }
    if let Some(title) = sel.title.as_deref()
        && title.len() >= 4
        && tf.code.contains(title)
    {
        return Some(format!("title:{title}"));
    }
    if let Some(aria) = sel.aria_label.as_deref()
        && aria.len() >= 4
        && tf.code.contains(aria)
    {
        return Some(format!("aria:{aria}"));
    }
    None
}

fn match_http_path(
    route_path: &str,
    static_siblings: &BTreeMap<String, BTreeSet<String>>,
    tf: &IndexedTestFile,
) -> bool {
    // Check if any literal in tf matches the route template
    let segs: Vec<&str> = route_path.split('/').filter(|s| !s.is_empty()).collect();
    for lit in &tf.path_literals {
        let stripped = lit.split(['?', '#']).next().unwrap_or(lit.as_str());
        let path_part = if let Some(rest) = stripped
            .strip_prefix("http://")
            .or_else(|| stripped.strip_prefix("https://"))
        {
            rest.find('/').map(|idx| &rest[idx..]).unwrap_or("/")
        } else if let Some(rest) = stripped.strip_prefix("mud://localhost") {
            rest
        } else {
            stripped
        };
        let lit_segs: Vec<&str> = path_part.split('/').filter(|s| !s.is_empty()).collect();
        if path_segments_match(&segs, &lit_segs, static_siblings) {
            return true;
        }
    }
    false
}

fn path_segments_match(
    route_segs: &[&str],
    lit_segs: &[&str],
    static_siblings: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    if route_segs.last().is_some_and(|s| *s == "*") {
        if lit_segs.len() < route_segs.len().saturating_sub(1) {
            return false;
        }
        return route_segs[..route_segs.len() - 1]
            .iter()
            .zip(lit_segs.iter())
            .all(|(r, l)| r == l);
    }
    if route_segs.len() != lit_segs.len() {
        return false;
    }
    let mut pref = String::new();
    for (r, l) in route_segs.iter().zip(lit_segs.iter()) {
        if r.starts_with('{') && r.ends_with('}') {
            if l.is_empty() {
                return false;
            }
            if let Some(sibs) = static_siblings.get(&pref)
                && sibs.contains(*l)
            {
                return false;
            }
            pref.push_str("/{}");
        } else {
            if r != l {
                return false;
            }
            pref.push('/');
            pref.push_str(r);
        }
    }
    true
}

fn assign_priority(kind: SurfaceKind, subtype: &str, method: &str) -> HolePriority {
    match kind {
        SurfaceKind::View => {
            if subtype == "page" || subtype == "surface" {
                HolePriority::P0
            } else {
                HolePriority::P1
            }
        }
        SurfaceKind::Modal => HolePriority::P0,
        SurfaceKind::Endpoint => {
            if subtype == "tauri_ipc" || matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
                HolePriority::P0
            } else {
                HolePriority::P1
            }
        }
        SurfaceKind::Action => match subtype {
            "control" => HolePriority::P1,
            "shortcut" | "event_binding" => HolePriority::P2,
            _ => HolePriority::P3,
        },
    }
}

fn suggest_test_target(kind: SurfaceKind, file: &str) -> String {
    match kind {
        SurfaceKind::View | SurfaceKind::Modal | SurfaceKind::Action => {
            "verifiers/test_ui_e2e.sh".to_owned()
        }
        SurfaceKind::Endpoint => {
            if file == "crates/mudroom-server/src/ui.rs" {
                "crates/mudroom-server/src/ui.rs".to_owned()
            } else if file == "crates/mudroom-server/src/ui_api.rs" {
                "crates/mudroom-server/src/ui_api.rs".to_owned()
            } else if file.starts_with("crates/mudroom-desktop/") {
                "crates/mudroom-desktop/src/desktop.rs".to_owned()
            } else {
                "verifiers/test_ui_e2e.sh".to_owned()
            }
        }
    }
}

fn evaluate_coverage(
    root: &Path,
    ctx: &ExtractContext,
    affected_files: Vec<String>,
    affected_tests: Vec<String>,
) -> CoverageReport {
    let tests = discover_test_files(root, &ctx.inline_rust_tests);

    // Precompute static siblings for dynamic HTTP route matching.
    let mut static_siblings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for ep in &ctx.map.endpoints {
        if ep.subtype == "http" && ep.path.starts_with('/') {
            let mut pref = String::new();
            for seg in ep.path.split('/').filter(|s| !s.is_empty()) {
                if seg.starts_with('{') && seg.ends_with('}') {
                    pref.push_str("/{}");
                } else {
                    static_siblings
                        .entry(pref.clone())
                        .or_default()
                        .insert(seg.to_owned());
                    pref.push('/');
                    pref.push_str(seg);
                }
            }
        }
    }

    let mut items = Vec::with_capacity(ctx.map.counts.total);

    for v in &ctx.map.views {
        let mut hits: BTreeMap<String, CoverageTier> = BTreeMap::new();
        let mut signals = BTreeSet::new();
        for tf in &tests {
            if tf.tier != CoverageTier::Cdp && tf.pkg != v.package {
                continue;
            }
            if let Some(sig) = match_selectors(tf, v.selectors.as_ref()) {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(sig);
                continue;
            }
            let view_attr = format!("view-{}", v.name);
            if has_ident_token(&tf.code, &view_attr)
                || ((v.subtype == "page" || v.subtype == "surface")
                    && (tf.code.contains(&format!("open_view(\"{}\"", v.name))
                        || tf.code.contains(&format!("dataset.view == \"{}\"", v.name))
                        || tf
                            .code
                            .contains(&format!("get(\"view\") != \"{}\"", v.name))))
            {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(format!("view:{}", v.name));
            }
        }
        items.push(finalize_coverage_item(CoverageItemSeed {
            id: &v.id,
            kind: SurfaceKind::View,
            subtype: &v.subtype,
            package: &v.package,
            file: &v.file,
            line: v.line,
            label: &v.label,
            method: "",
            hits,
            signals,
            selectors: v.selectors.clone(),
        }));
    }

    for m in &ctx.map.modals {
        let mut hits: BTreeMap<String, CoverageTier> = BTreeMap::new();
        let mut signals = BTreeSet::new();
        for tf in &tests {
            if tf.tier != CoverageTier::Cdp && tf.pkg != m.package {
                continue;
            }
            if let Some(sig) = match_selectors(tf, m.selectors.as_ref()) {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(sig);
                continue;
            }
            if m.label.len() >= 5 && tf.literals.contains(&m.label) {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(format!("label:{}", m.label));
            }
        }
        items.push(finalize_coverage_item(CoverageItemSeed {
            id: &m.id,
            kind: SurfaceKind::Modal,
            subtype: &m.subtype,
            package: &m.package,
            file: &m.file,
            line: m.line,
            label: &m.label,
            method: "",
            hits,
            signals,
            selectors: m.selectors.clone(),
        }));
    }

    for ep in &ctx.map.endpoints {
        let mut hits: BTreeMap<String, CoverageTier> = BTreeMap::new();
        let mut signals = BTreeSet::new();
        for tf in &tests {
            if ep.subtype == "tauri_protocol" {
                if (tf.pkg == ep.package || tf.tier == CoverageTier::Cdp)
                    && tf.code.contains("mud://")
                {
                    hits.insert(tf.display_path.clone(), tf.tier);
                    signals.insert("protocol:mud://".to_owned());
                }
                continue;
            }
            if ep.subtype == "tauri_ipc" {
                if (tf.pkg == ep.package || tf.tier == CoverageTier::Cdp)
                    && let Some(handler) = ep.handler.as_deref()
                    && has_word(&tf.code, handler)
                {
                    hits.insert(tf.display_path.clone(), tf.tier);
                    signals.insert(format!("ipc:{handler}"));
                }
                continue;
            }
            if let Some(handler) = ep.handler.as_deref()
                && handler.len() >= 6
                && tf.pkg == ep.package
                && has_word(&tf.code, handler)
            {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(format!("handler:{handler}"));
                continue;
            }
            if tf.methods.contains(&ep.method) && match_http_path(&ep.path, &static_siblings, tf) {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(format!("{} {}", ep.method, ep.path));
            }
        }
        items.push(finalize_coverage_item(CoverageItemSeed {
            id: &ep.id,
            kind: SurfaceKind::Endpoint,
            subtype: &ep.subtype,
            package: &ep.package,
            file: &ep.file,
            line: ep.line,
            label: &ep.label,
            method: &ep.method,
            hits,
            signals,
            selectors: None,
        }));
    }

    for a in &ctx.map.actions {
        let mut hits: BTreeMap<String, CoverageTier> = BTreeMap::new();
        let mut signals = BTreeSet::new();
        for tf in &tests {
            if tf.tier != CoverageTier::Cdp && tf.pkg != a.package {
                continue;
            }
            if let Some(sig) = match_selectors(tf, a.selectors.as_ref()) {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(sig);
                continue;
            }
            if a.subtype == "shortcut"
                && let Some(chord) = a.chord.as_deref()
                && match_shortcut_chord(tf, chord)
            {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(format!("shortcut:{chord}"));
                continue;
            }
            if a.explicit_label == Some(true)
                && a.label.len() >= 5
                && tf.literals.contains(&a.label)
            {
                hits.insert(tf.display_path.clone(), tf.tier);
                signals.insert(format!("label:{}", a.label));
            }
        }
        items.push(finalize_coverage_item(CoverageItemSeed {
            id: &a.id,
            kind: SurfaceKind::Action,
            subtype: &a.subtype,
            package: &a.package,
            file: &a.file,
            line: a.line,
            label: &a.label,
            method: "",
            hits,
            signals,
            selectors: a.selectors.clone(),
        }));
    }

    build_coverage_report_from_items(
        &ctx.map.scope,
        items,
        tests.len(),
        ctx.inline_rust_tests.len(),
        affected_files,
        affected_tests,
    )
}

fn match_shortcut_chord(tf: &IndexedTestFile, chord: &str) -> bool {
    if chord.contains("Esc") {
        return tf.literals.contains("Escape")
            || tf.code.contains("key: 'Escape'")
            || tf.code.contains("key: \"Escape\"");
    }
    if chord.len() == 1 {
        return tf.literals.contains(chord)
            && (tf.code.contains("dispatchKeyEvent")
                || tf.code.contains("KeyboardEvent")
                || tf.code.contains("press_key")
                || tf.code.contains("keyboard"));
    }
    tf.literals.contains(chord) || has_ident_token(&tf.code, chord)
}

struct CoverageItemSeed<'a> {
    id: &'a str,
    kind: SurfaceKind,
    subtype: &'a str,
    package: &'a str,
    file: &'a str,
    line: usize,
    label: &'a str,
    method: &'a str,
    hits: BTreeMap<String, CoverageTier>,
    signals: BTreeSet<String>,
    selectors: Option<ElementSelectors>,
}

fn finalize_coverage_item(seed: CoverageItemSeed<'_>) -> CoverageItem {
    let CoverageItemSeed {
        id,
        kind,
        subtype,
        package,
        file,
        line,
        label,
        method,
        hits,
        signals,
        selectors,
    } = seed;
    let covered = !hits.is_empty();
    let status = if covered {
        CoverageStatus::Covered
    } else {
        CoverageStatus::Uncovered
    };
    let priority = assign_priority(kind, subtype, method);
    let test_files: Vec<String> = hits.keys().cloned().collect();
    let tiers: Vec<CoverageTier> = hits
        .values()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let reason = if covered {
        None
    } else if matches!(kind, SurfaceKind::Action | SurfaceKind::Modal)
        && selectors.as_ref().is_none_or(|s| !s.has_stable_selector())
    {
        Some("no_stable_selector_or_test".to_owned())
    } else {
        Some("no_matching_test".to_owned())
    };
    CoverageItem {
        id: id.to_owned(),
        kind,
        subtype: subtype.to_owned(),
        package: package.to_owned(),
        file: file.to_owned(),
        line,
        label: label.to_owned(),
        status,
        priority,
        test_files,
        tiers,
        matched_signals: signals.into_iter().collect(),
        reason,
        suggested_test: suggest_test_target(kind, file),
        selectors,
    }
}

fn make_stats(total: usize, covered: usize) -> DimensionStats {
    let uncovered = total.saturating_sub(covered);
    let pct = if total == 0 {
        100.0
    } else {
        ((covered as f64 / total as f64) * 1000.0).round() / 10.0
    };
    DimensionStats {
        total,
        covered,
        uncovered,
        pct,
    }
}

fn stats_for<'a>(items: impl Iterator<Item = &'a CoverageItem>) -> DimensionStats {
    let mut total = 0usize;
    let mut covered = 0usize;
    for it in items {
        total += 1;
        if it.status == CoverageStatus::Covered {
            covered += 1;
        }
    }
    make_stats(total, covered)
}

fn build_coverage_report_from_items(
    scope: &str,
    mut items: Vec<CoverageItem>,
    test_files_scanned: usize,
    inline_rust_test_files: usize,
    affected_files: Vec<String>,
    affected_tests: Vec<String>,
) -> CoverageReport {
    items.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });

    let summary = CoverageSummary {
        views: stats_for(items.iter().filter(|i| i.kind == SurfaceKind::View)),
        modals: stats_for(items.iter().filter(|i| i.kind == SurfaceKind::Modal)),
        endpoints: stats_for(items.iter().filter(|i| i.kind == SurfaceKind::Endpoint)),
        actions: stats_for(items.iter().filter(|i| i.kind == SurfaceKind::Action)),
        overall: stats_for(items.iter()),
    };

    let mut pkg_map: BTreeMap<String, Vec<&CoverageItem>> = BTreeMap::new();
    for it in &items {
        pkg_map.entry(it.package.clone()).or_default().push(it);
    }
    let by_package: Vec<PackageCoverage> = pkg_map
        .into_iter()
        .map(|(pkg, p_items)| PackageCoverage {
            package: pkg,
            views: stats_for(
                p_items
                    .iter()
                    .copied()
                    .filter(|i| i.kind == SurfaceKind::View),
            ),
            modals: stats_for(
                p_items
                    .iter()
                    .copied()
                    .filter(|i| i.kind == SurfaceKind::Modal),
            ),
            endpoints: stats_for(
                p_items
                    .iter()
                    .copied()
                    .filter(|i| i.kind == SurfaceKind::Endpoint),
            ),
            actions: stats_for(
                p_items
                    .iter()
                    .copied()
                    .filter(|i| i.kind == SurfaceKind::Action),
            ),
            overall: stats_for(p_items.into_iter()),
        })
        .collect();

    let mut holes: Vec<CoverageItem> = items
        .iter()
        .filter(|i| i.status == CoverageStatus::Uncovered)
        .cloned()
        .collect();
    holes.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.package.cmp(&b.package))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });

    let holes_by_priority = HolesByPriority {
        p0: holes
            .iter()
            .filter(|h| h.priority == HolePriority::P0)
            .count(),
        p1: holes
            .iter()
            .filter(|h| h.priority == HolePriority::P1)
            .count(),
        p2: holes
            .iter()
            .filter(|h| h.priority == HolePriority::P2)
            .count(),
        p3: holes
            .iter()
            .filter(|h| h.priority == HolePriority::P3)
            .count(),
    };

    CoverageReport {
        schema_version: MAP_SCHEMA_VERSION,
        scope: scope.to_owned(),
        test_files_scanned,
        inline_rust_test_files,
        affected_files,
        affected_tests,
        summary,
        by_package,
        holes_by_priority,
        items,
        holes,
    }
}

// ---------------------------------------------------------------------------
// --affected [<ref>] and --files <a,b> resolution
// ---------------------------------------------------------------------------

fn collect_changed_files(
    root: &Path,
    explicit_files: &[String],
    base_ref: Option<&str>,
) -> Result<Vec<String>> {
    let mut set = BTreeSet::new();
    let push_raw = |raw: &str, out: &mut BTreeSet<String>| {
        for part in raw.split([',', ';', '\n']) {
            let trimmed = part.trim().trim_start_matches("./");
            if !trimmed.is_empty() {
                let rel = if let Some(rest) = trimmed.strip_prefix(&format!("{}/", to_posix(root)))
                {
                    rest.to_owned()
                } else {
                    trimmed.to_owned()
                };
                out.insert(rel);
            }
        }
    };

    if !explicit_files.is_empty() {
        for f in explicit_files {
            push_raw(f, &mut set);
        }
        return Ok(set.into_iter().collect());
    }
    if let Ok(env_files) = env::var("MUDROOM_CHANGED_FILES")
        && !env_files.trim().is_empty()
    {
        push_raw(&env_files, &mut set);
        return Ok(set.into_iter().collect());
    }

    if root.join(".git").exists() {
        if let Some(r) = base_ref
            && r.starts_with('-')
        {
            bail!("invalid --affected git ref '{r}': must not start with '-'");
        }
        let diff_ref = base_ref.unwrap_or("HEAD");
        let push_lines = |raw: &str, out: &mut BTreeSet<String>| {
            for line in raw.lines() {
                let trimmed = line.trim().trim_start_matches("./");
                if !trimmed.is_empty() {
                    out.insert(trimmed.to_owned());
                }
            }
        };

        // Diff against base_ref (or HEAD; allow unborn HEAD only when base_ref is omitted).
        let diff_out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "diff",
                "--no-renames",
                "--name-only",
                "--end-of-options",
                diff_ref,
                "--",
            ])
            .output()
            .with_context(|| format!("run git diff against {diff_ref}"))?;
        if diff_out.status.success() {
            push_lines(&String::from_utf8_lossy(&diff_out.stdout), &mut set);
        } else {
            let is_unborn_head = base_ref.is_none()
                && Command::new("git")
                    .arg("-C")
                    .arg(root)
                    .args(["rev-parse", "--verify", "HEAD"])
                    .output()
                    .is_ok_and(|o| !o.status.success());
            if !is_unborn_head {
                let err = String::from_utf8_lossy(&diff_out.stderr).trim().to_owned();
                bail!("git diff against '{diff_ref}' failed: {err}");
            }
        }

        for args in [
            vec!["diff", "--no-renames", "--cached", "--name-only", "--"],
            vec!["ls-files", "--others", "--exclude-standard", "--"],
        ] {
            let res = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(&args)
                .output()
                .with_context(|| format!("run git {}", args.join(" ")))?;
            if !res.status.success() {
                let err = String::from_utf8_lossy(&res.stderr).trim().to_owned();
                bail!("git {} failed: {err}", args.join(" "));
            }
            push_lines(&String::from_utf8_lossy(&res.stdout), &mut set);
        }
    }
    Ok(set.into_iter().collect())
}

fn resolve_affected(
    ctx: &ExtractContext,
    direct_changed: &[String],
    scope_rel: &str,
) -> (Vec<String>, BTreeSet<String>) {
    let mut rev_imports: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (importer, targets) in &ctx.imports_by_file {
        for target in targets {
            rev_imports
                .entry(target.clone())
                .or_default()
                .push(importer.clone());
        }
    }

    let mut affected_files: BTreeSet<String> = direct_changed.iter().cloned().collect();
    let mut queue: Vec<String> = direct_changed.to_vec();

    // If server endpoint files changed, also mark JS callers referencing those endpoints.
    let mut changed_ep_paths = Vec::new();
    for ep in &ctx.map.endpoints {
        if affected_files.contains(&ep.file) && ep.path.starts_with("/api/") {
            let prefix = ep.path.split("/{").next().unwrap_or(&ep.path).to_owned();
            changed_ep_paths.push(prefix);
        }
    }
    if !changed_ep_paths.is_empty() {
        for (js_file, refs) in &ctx.api_refs_by_file {
            if refs
                .iter()
                .any(|r| changed_ep_paths.iter().any(|p| r.starts_with(p)))
                && affected_files.insert(js_file.clone())
            {
                queue.push(js_file.clone());
            }
        }
    }

    // BFS reverse import graph across JS modules.
    while let Some(cur) = queue.pop() {
        if let Some(importers) = rev_imports.get(&cur) {
            for imp in importers {
                if scope_matches(imp, scope_rel) && affected_files.insert(imp.clone()) {
                    queue.push(imp.clone());
                }
            }
        }
    }

    let mut affected_ids = BTreeSet::new();
    for v in &ctx.map.views {
        if affected_files.contains(&v.file) {
            affected_ids.insert(v.id.clone());
        }
    }
    for m in &ctx.map.modals {
        if affected_files.contains(&m.file) {
            affected_ids.insert(m.id.clone());
        }
    }
    for e in &ctx.map.endpoints {
        if affected_files.contains(&e.file) {
            affected_ids.insert(e.id.clone());
        }
    }
    for a in &ctx.map.actions {
        if affected_files.contains(&a.file) {
            affected_ids.insert(a.id.clone());
        }
    }

    (affected_files.into_iter().collect(), affected_ids)
}

fn derive_affected_tests(
    root: &Path,
    affected_files: &[String],
    affected_ids: &BTreeSet<String>,
) -> Vec<String> {
    let mut tests = BTreeSet::new();
    let has_web_change = affected_files.iter().any(|f| f.starts_with("web/"));
    let has_server_change = affected_files
        .iter()
        .any(|f| f.starts_with("crates/mudroom-server/"));
    let has_desktop_change = affected_files
        .iter()
        .any(|f| f.starts_with("crates/mudroom-desktop/"));
    let has_cli_change = affected_files
        .iter()
        .any(|f| f.starts_with("crates/mudroom-cli/"));

    if (has_web_change
        || !affected_ids.is_empty()
        || affected_files
            .iter()
            .any(|f| f == "verifiers/test_ui_e2e.sh"))
        && root.join("verifiers/test_ui_e2e.sh").is_file()
    {
        tests.insert("verifiers/test_ui_e2e.sh".to_owned());
    }
    if has_server_change {
        tests.insert("crates/mudroom-server".to_owned());
    }
    if has_desktop_change {
        tests.insert("crates/mudroom-desktop".to_owned());
    }
    if has_cli_change {
        tests.insert("crates/mudroom-cli".to_owned());
    }
    for f in affected_files {
        if f.starts_with("crates/mudroom-cli/tests/") {
            tests.insert(f.clone());
        }
    }
    tests.into_iter().collect()
}

fn filter_map_by_ids(map: &MapReport, ids: &BTreeSet<String>) -> MapReport {
    let views: Vec<_> = map
        .views
        .iter()
        .filter(|x| ids.contains(&x.id))
        .cloned()
        .collect();
    let modals: Vec<_> = map
        .modals
        .iter()
        .filter(|x| ids.contains(&x.id))
        .cloned()
        .collect();
    let endpoints: Vec<_> = map
        .endpoints
        .iter()
        .filter(|x| ids.contains(&x.id))
        .cloned()
        .collect();
    let actions: Vec<_> = map
        .actions
        .iter()
        .filter(|x| ids.contains(&x.id))
        .cloned()
        .collect();
    let counts = SurfaceCounts {
        views: views.len(),
        modals: modals.len(),
        endpoints: endpoints.len(),
        actions: actions.len(),
        total: views.len() + modals.len() + endpoints.len() + actions.len(),
    };
    MapReport {
        schema_version: map.schema_version,
        scope: map.scope.clone(),
        counts,
        views,
        modals,
        endpoints,
        actions,
        live: map.live.clone(),
    }
}

// ---------------------------------------------------------------------------
// Checklist & Markdown formatters
// ---------------------------------------------------------------------------

fn describe_check(it: &CoverageItem) -> String {
    let prefix = if it.status == CoverageStatus::Uncovered {
        "Verify"
    } else {
        "Confirm regression check for"
    };
    match it.kind {
        SurfaceKind::View => format!(
            "{prefix} {} \"{}\" renders cleanly, handles empty/error states, and passes desktop + mobile CDP.",
            it.subtype, it.label
        ),
        SurfaceKind::Modal => format!(
            "{prefix} {} \"{}\" opens, completes/cancels, closes on Escape/backdrop, and restores focus.",
            it.subtype, it.label
        ),
        SurfaceKind::Endpoint => format!(
            "{prefix} {} happy path, validation/error path, and response contract.",
            it.label
        ),
        SurfaceKind::Action => format!(
            "{prefix} {} \"{}\" interaction, keyboard parity, and state persistence.",
            it.subtype, it.label
        ),
    }
}

fn build_checklist(report: &CoverageReport, mode: &str) -> ChecklistReport {
    let mut source: Vec<&CoverageItem> = if mode == "affected" {
        let mut all: Vec<&CoverageItem> = report.items.iter().collect();
        all.sort_by(|a, b| {
            let a_unc = a.status == CoverageStatus::Uncovered;
            let b_unc = b.status == CoverageStatus::Uncovered;
            b_unc
                .cmp(&a_unc)
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.package.cmp(&b.package))
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.id.cmp(&b.id))
        });
        all
    } else {
        report.holes.iter().collect()
    };
    let items: Vec<ChecklistEntry> = source
        .drain(..)
        .map(|it| ChecklistEntry {
            id: it.id.clone(),
            priority: it.priority,
            status: it.status,
            kind: it.kind,
            subtype: it.subtype.clone(),
            package: it.package.clone(),
            location: format!("{}:{}", it.file, it.line),
            label: it.label.clone(),
            suggested_test: it.suggested_test.clone(),
            check: describe_check(it),
        })
        .collect();
    ChecklistReport {
        schema_version: MAP_SCHEMA_VERSION,
        scope: report.scope.clone(),
        mode: mode.to_owned(),
        total: items.len(),
        items,
    }
}

fn format_map_markdown(map: &MapReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Mudroom UI & API Surface Map (`{}`)\n\n",
        map.scope
    ));
    out.push_str(&format!(
        "- Views: **{}**\n- Modals: **{}**\n- Endpoints: **{}**\n- Actions: **{}**\n- Total: **{}**\n\n",
        map.counts.views, map.counts.modals, map.counts.endpoints, map.counts.actions, map.counts.total
    ));
    if let Some(live) = &map.live {
        out.push_str(&format!(
            "## Live Chrome CDP Crawl (`{}` @ `{}`)\n\n- Live elements: **{}**\n- Matched static IDs: **{}**\n- Runtime-only elements: **{}**\n\n",
            live.mode, live.viewport, live.total_live_elements, live.verified_static_ids, live.runtime_only_count
        ));
    }
    out
}

fn format_coverage_holes_markdown(
    report: &CoverageReport,
    max_holes: usize,
    with_frontmatter: bool,
    existing_updated: Option<&str>,
) -> String {
    let mut out = String::new();
    if with_frontmatter {
        let upd = existing_updated.unwrap_or(DEFAULT_SPEC_UPDATED);
        out.push_str(&format!(
            "---\ntitle: UI & API Coverage Holes\nstatus: active\nsummary: Ranked uncovered UI views, modals, endpoints, and interactive controls generated by mud map coverage --update.\nupdated: {upd}\n---\n\n"
        ));
    }
    out.push_str(&format!(
        "# UI & API Coverage Holes (`{}`)\n\n",
        report.scope
    ));
    out.push_str(&format!(
        "- Test suites scanned: **{}** (inline Rust `#[cfg(test)]`: **{}**)\n",
        report.test_files_scanned, report.inline_rust_test_files
    ));
    out.push_str(&format!(
        "- Overall coverage: **{}/{} ({:.1}%)**\n",
        report.summary.overall.covered, report.summary.overall.total, report.summary.overall.pct
    ));
    out.push_str(&format!(
        "  - Views: {}/{} ({:.1}%)\n  - Modals: {}/{} ({:.1}%)\n  - Endpoints: {}/{} ({:.1}%)\n  - Actions: {}/{} ({:.1}%)\n",
        report.summary.views.covered,
        report.summary.views.total,
        report.summary.views.pct,
        report.summary.modals.covered,
        report.summary.modals.total,
        report.summary.modals.pct,
        report.summary.endpoints.covered,
        report.summary.endpoints.total,
        report.summary.endpoints.pct,
        report.summary.actions.covered,
        report.summary.actions.total,
        report.summary.actions.pct,
    ));
    out.push_str(&format!(
        "- Uncovered holes: **{}** (P0={}, P1={}, P2={}, P3={})\n\n",
        report.holes.len(),
        report.holes_by_priority.p0,
        report.holes_by_priority.p1,
        report.holes_by_priority.p2,
        report.holes_by_priority.p3,
    ));
    if !report.affected_files.is_empty() {
        out.push_str(&format!(
            "- Affected files ({}): {}\n",
            report.affected_files.len(),
            report
                .affected_files
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !report.affected_tests.is_empty() {
        out.push_str(&format!(
            "- Affected test targets ({}): {}\n\n",
            report.affected_tests.len(),
            report
                .affected_tests
                .iter()
                .map(|t| format!("`{t}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    } else if !report.affected_files.is_empty() {
        out.push('\n');
    }

    if report.holes.is_empty() {
        out.push_str("No uncovered holes found.\n");
        return out;
    }

    let limit = if max_holes == 0 {
        report.holes.len()
    } else {
        max_holes.min(report.holes.len())
    };
    if limit < report.holes.len() {
        out.push_str(&format!(
            "Showing top **{limit}** of **{}** holes (see `specs/ui-map.json` for full list).\n\n",
            report.holes.len()
        ));
    }
    out.push_str("| Priority | Kind | Subtype | Label | Location | Suggested Test |\n");
    out.push_str("|---|---|---|---|---|---|\n");
    for h in &report.holes[..limit] {
        let safe_label = h.label.replace('|', "\\|").replace('\n', " ");
        out.push_str(&format!(
            "| {} | {:?} | `{}` | {} | `{}:{}` | `{}` |\n",
            h.priority.as_str(),
            h.kind,
            h.subtype,
            safe_label,
            h.file,
            h.line,
            h.suggested_test
        ));
    }
    out
}

fn format_checklist_markdown(
    checklist: &ChecklistReport,
    max_items: usize,
    with_frontmatter: bool,
    existing_updated: Option<&str>,
) -> String {
    let mut out = String::new();
    if with_frontmatter {
        let upd = existing_updated.unwrap_or(DEFAULT_SPEC_UPDATED);
        out.push_str(&format!(
            "---\ntitle: UI & API Verification Checklist\nstatus: active\nsummary: Actionable verification checklist for uncovered UI/API surfaces generated by mud map coverage --update.\nupdated: {upd}\n---\n\n"
        ));
    }
    out.push_str(&format!(
        "# UI & API Verification Checklist (`{}`, mode: `{}`)\n\nTotal items: **{}**\n\n",
        checklist.scope, checklist.mode, checklist.total
    ));
    if checklist.items.is_empty() {
        out.push_str("Nothing to check.\n");
        return out;
    }
    let limit = if max_items == 0 {
        checklist.items.len()
    } else {
        max_items.min(checklist.items.len())
    };
    if limit < checklist.items.len() {
        out.push_str(&format!(
            "Showing first **{limit}** of **{}** items (full list in `specs/ui-checklist.json`).\n\n",
            checklist.items.len()
        ));
    }
    for it in &checklist.items[..limit] {
        let badge = if it.status == CoverageStatus::Uncovered {
            "HOLE"
        } else {
            "COVERED"
        };
        let safe_check = it.check.replace('\n', " ");
        out.push_str(&format!(
            "- [ ] **[{} · {}]** `{}` (`{}` -> `{}`) — {}\n",
            it.priority.as_str(),
            badge,
            it.id,
            it.location,
            it.suggested_test,
            safe_check
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Self-updating checked-in artifacts & monotonic ratchet (--update)
// ---------------------------------------------------------------------------

fn read_existing_frontmatter_updated(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        let t = line.trim();
        if t == "---" {
            break;
        }
        if let Some(rest) = t.strip_prefix("updated:") {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if val.len() == 10 {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn build_checked_in_ui_map(map: &MapReport, report: &CoverageReport) -> CheckedInUiMap {
    let by_id: BTreeMap<&str, &CoverageItem> =
        report.items.iter().map(|it| (it.id.as_str(), it)).collect();
    let stamp = |id: &str| -> ItemCoverageStamp {
        let it = by_id[id];
        ItemCoverageStamp {
            status: it.status,
            priority: it.priority,
            tiers: it.tiers.clone(),
            test_files: it.test_files.clone(),
            matched_signals: it.matched_signals.clone(),
            reason: it.reason.clone(),
            suggested_test: it.suggested_test.clone(),
        }
    };
    CheckedInUiMap {
        schema_version: map.schema_version,
        scope: map.scope.clone(),
        counts: map.counts.clone(),
        summary: report.summary.clone(),
        holes_by_priority: report.holes_by_priority.clone(),
        by_package: report.by_package.clone(),
        views: map
            .views
            .iter()
            .map(|e| StampedViewEntry {
                entry: e.clone(),
                coverage: stamp(&e.id),
            })
            .collect(),
        modals: map
            .modals
            .iter()
            .map(|e| StampedModalEntry {
                entry: e.clone(),
                coverage: stamp(&e.id),
            })
            .collect(),
        endpoints: map
            .endpoints
            .iter()
            .map(|e| StampedEndpointEntry {
                entry: e.clone(),
                coverage: stamp(&e.id),
            })
            .collect(),
        actions: map
            .actions
            .iter()
            .map(|e| StampedActionEntry {
                entry: e.clone(),
                coverage: stamp(&e.id),
            })
            .collect(),
    }
}

fn compute_ratchet(
    existing: Option<&UiCoverageRatchet>,
    report: &CoverageReport,
    reset_ratchet: bool,
) -> UiCoverageRatchet {
    if reset_ratchet || existing.is_none() {
        return UiCoverageRatchet {
            schema_version: MAP_SCHEMA_VERSION,
            min_overall_pct: report.summary.overall.pct,
            min_views_pct: report.summary.views.pct,
            min_modals_pct: report.summary.modals.pct,
            min_endpoints_pct: report.summary.endpoints.pct,
            min_actions_pct: report.summary.actions.pct,
            max_p0_holes: report.holes_by_priority.p0,
        };
    }
    let prev = existing.expect("checked above");
    UiCoverageRatchet {
        schema_version: MAP_SCHEMA_VERSION,
        min_overall_pct: prev.min_overall_pct.max(report.summary.overall.pct),
        min_views_pct: prev.min_views_pct.max(report.summary.views.pct),
        min_modals_pct: prev.min_modals_pct.max(report.summary.modals.pct),
        min_endpoints_pct: prev.min_endpoints_pct.max(report.summary.endpoints.pct),
        min_actions_pct: prev.min_actions_pct.max(report.summary.actions.pct),
        max_p0_holes: prev.max_p0_holes.min(report.holes_by_priority.p0),
    }
}

fn render_ratchet_toml(r: &UiCoverageRatchet) -> String {
    format!(
        "# Monotonic UI & API surface coverage ratchet managed by `mud map --update`.\n\
         # Floors auto-bump upward when coverage improves and never lower unless `--reset-ratchet` is passed.\n\
         schema_version = {}\n\
         min_overall_pct = {:.1}\n\
         min_views_pct = {:.1}\n\
         min_modals_pct = {:.1}\n\
         min_endpoints_pct = {:.1}\n\
         min_actions_pct = {:.1}\n\
         max_p0_holes = {}\n",
        r.schema_version,
        r.min_overall_pct,
        r.min_views_pct,
        r.min_modals_pct,
        r.min_endpoints_pct,
        r.min_actions_pct,
        r.max_p0_holes,
    )
}

fn read_ratchet(path: &Path) -> Result<Option<UiCoverageRatchet>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(path).with_context(|| format!("read ratchet {}", path.display()))?;
    let parsed: UiCoverageRatchet =
        toml::from_str(&raw).with_context(|| format!("parse ratchet {}", path.display()))?;
    Ok(Some(parsed))
}

fn enforce_ratchet(root: &Path, report: &CoverageReport) -> Result<()> {
    let ratchet_path = root.join("verifiers/ui_coverage_ratchet.toml");
    let Some(r) = read_ratchet(&ratchet_path)? else {
        bail!(
            "UI coverage ratchet file missing: {} (run `mud map coverage --update` first)",
            ratchet_path.display()
        );
    };
    let mut violations = Vec::new();
    if report.summary.overall.pct < r.min_overall_pct {
        violations.push(format!(
            "overall {:.1}% < min {:.1}%",
            report.summary.overall.pct, r.min_overall_pct
        ));
    }
    if report.summary.views.pct < r.min_views_pct {
        violations.push(format!(
            "views {:.1}% < min {:.1}%",
            report.summary.views.pct, r.min_views_pct
        ));
    }
    if report.summary.modals.pct < r.min_modals_pct {
        violations.push(format!(
            "modals {:.1}% < min {:.1}%",
            report.summary.modals.pct, r.min_modals_pct
        ));
    }
    if report.summary.endpoints.pct < r.min_endpoints_pct {
        violations.push(format!(
            "endpoints {:.1}% < min {:.1}%",
            report.summary.endpoints.pct, r.min_endpoints_pct
        ));
    }
    if report.summary.actions.pct < r.min_actions_pct {
        violations.push(format!(
            "actions {:.1}% < min {:.1}%",
            report.summary.actions.pct, r.min_actions_pct
        ));
    }
    if report.holes_by_priority.p0 > r.max_p0_holes {
        violations.push(format!(
            "P0 holes {} > max {}",
            report.holes_by_priority.p0, r.max_p0_holes
        ));
    }
    if !violations.is_empty() {
        bail!(
            "UI coverage ratchet failed ({}): {}",
            ratchet_path.display(),
            violations.join("; ")
        );
    }
    Ok(())
}

fn write_checked_in_artifacts(
    root: &Path,
    map: &MapReport,
    report: &CoverageReport,
    checklist: &ChecklistReport,
    max_holes: usize,
    reset_ratchet: bool,
) -> Result<Vec<String>> {
    let specs_dir = root.join("specs");
    let verifiers_dir = root.join("verifiers");
    fs::create_dir_all(&specs_dir)?;
    fs::create_dir_all(&verifiers_dir)?;

    let ui_map_path = specs_dir.join("ui-map.json");
    let holes_md_path = specs_dir.join("ui-coverage-holes.md");
    let chk_json_path = specs_dir.join("ui-checklist.json");
    let chk_md_path = specs_dir.join("ui-checklist.md");
    let ratchet_path = verifiers_dir.join("ui_coverage_ratchet.toml");

    let holes_updated = read_existing_frontmatter_updated(&holes_md_path);
    let chk_updated = read_existing_frontmatter_updated(&chk_md_path);

    let checked_in_map = build_checked_in_ui_map(map, report);
    let existing_ratchet = read_ratchet(&ratchet_path)?;
    let next_ratchet = compute_ratchet(existing_ratchet.as_ref(), report, reset_ratchet);

    let mut written = Vec::new();
    if write_if_changed(&ui_map_path, &to_pretty_json(&checked_in_map)?)? {
        written.push("specs/ui-map.json".to_owned());
    }
    let holes_md =
        format_coverage_holes_markdown(report, max_holes, true, holes_updated.as_deref());
    if write_if_changed(&holes_md_path, &holes_md)? {
        written.push("specs/ui-coverage-holes.md".to_owned());
    }
    if write_if_changed(&chk_json_path, &to_pretty_json(checklist)?)? {
        written.push("specs/ui-checklist.json".to_owned());
    }
    let chk_md = format_checklist_markdown(checklist, max_holes, true, chk_updated.as_deref());
    if write_if_changed(&chk_md_path, &chk_md)? {
        written.push("specs/ui-checklist.md".to_owned());
    }
    if write_if_changed(&ratchet_path, &render_ratchet_toml(&next_ratchet))? {
        written.push("verifiers/ui_coverage_ratchet.toml".to_owned());
    }

    Ok(written)
}

fn to_pretty_json<T: Serialize>(v: &T) -> Result<String> {
    let mut s = serde_json::to_string_pretty(v)?;
    s.push('\n');
    Ok(s)
}

fn write_if_changed(path: &Path, content: &str) -> Result<bool> {
    if let Ok(existing) = fs::read_to_string(path)
        && existing == content
    {
        return Ok(false);
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create temp file in {}", parent.display()))?;
    tmp.write_all(content.as_bytes())?;
    tmp.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o644))?;
    }
    tmp.persist(path)
        .map_err(|e| anyhow!("persist {}: {}", path.display(), e.error))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Live Chrome CDP DOM crawl & screenshots (reusing ui_e2e_harness + Python3)
// ---------------------------------------------------------------------------

struct CdpOutcome {
    map: MapReport,
    gallery: Option<String>,
    screenshot_count: usize,
}

const CDP_RUNNER_PY: &str = r#"
import base64
import binascii
import html
import json
import os
import pathlib
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

req_path = pathlib.Path(sys.argv[1])
req = json.loads(req_path.read_text(encoding="utf-8"))
root = pathlib.Path(req["root"]).resolve()
chrome_bin = req["chrome_bin"]
harness_bin = req.get("harness_bin") or ""
base_url = req.get("url") or ""
do_live = bool(req["live"])
do_screenshots = bool(req["screenshots"])
out_dir = pathlib.Path(req["out_dir"]).resolve() if req.get("out_dir") else None
viewports = req["viewports"]
scheme = req["scheme"]
filter_terms = [t.strip().lower() for t in (req.get("filter") or "").split(",") if t.strip()]
timeout_s = max(2.0, float(req.get("timeout_ms", 15000)) / 1000.0)
static_map = req["map"]

def make_png(width: int, height: int) -> bytes:
    def chunk(ctype: bytes, data: bytes) -> bytes:
        import zlib
        crc = binascii.crc32(ctype + data) & 0xFFFFFFFF
        return struct.pack("!I", len(data)) + ctype + data + struct.pack("!I", crc)
    import zlib
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            rows.extend((int(40 + 180 * x / max(1, width - 1)), int(80 + 120 * y / max(1, height - 1)), 120))
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack("!IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(bytes(rows)))
        + chunk(b"IEND", b"")
    )

def ws_connect(url: str):
    rest = url[5:]
    hostport, path = rest.split("/", 1)
    host, port = hostport.split(":")
    s = socket.create_connection((host, int(port)), timeout=15)
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((
        f"GET /{path} HTTP/1.1\r\nHost: {hostport}\r\nUpgrade: websocket\r\n"
        f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    ).encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = s.recv(4096)
        if not chunk:
            raise RuntimeError("WebSocket handshake closed")
        buf += chunk
    return s

def ws_send(s, text: str):
    data = text.encode("utf-8")
    mask = os.urandom(4)
    header = bytearray([0x81])
    n = len(data)
    if n < 126:
        header.append(0x80 | n)
    elif n < 65536:
        header.append(0x80 | 126)
        header.extend(struct.pack("!H", n))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack("!Q", n))
    header.extend(mask)
    s.sendall(bytes(header) + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

def ws_recv(s) -> str:
    def read_exact(k: int) -> bytes:
        out = b""
        while len(out) < k:
            chunk = s.recv(k - len(out))
            if not chunk:
                raise EOFError("WebSocket closed")
            out += chunk
        return out
    while True:
        b1, b2 = read_exact(2)
        opcode = b1 & 0x0F
        length = b2 & 0x7F
        if length == 126:
            length = struct.unpack("!H", read_exact(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", read_exact(8))[0]
        if b2 & 0x80:
            mask = read_exact(4)
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(read_exact(length)))
        else:
            payload = read_exact(length)
        if opcode == 0x8:
            raise EOFError("WebSocket close")
        if opcode == 0x9:
            s.sendall(bytes(bytearray([0x8A, 0x80]) + os.urandom(4)))
            continue
        if opcode == 0xA:
            continue
        return payload.decode("utf-8", errors="replace")

class Cdp:
    def __init__(self, ws_url: str):
        self.sock = ws_connect(ws_url)
        self.mid = 1
        self.console_errors = []
        self.network_failures = []

    def _rec(self, msg):
        m = msg.get("method", "")
        p = msg.get("params", {})
        if m == "Runtime.exceptionThrown":
            self.console_errors.append(f"JS exception: {json.dumps(p.get('exceptionDetails', {}))}")
        elif m == "Runtime.consoleAPICalled" and p.get("type") == "error":
            txt = " ".join(str(a.get("value", a.get("description", ""))) for a in p.get("args", []))
            self.console_errors.append(f"console.error: {txt}")
        elif m == "Network.responseReceived":
            resp = p.get("response", {})
            st = int(resp.get("status", 0))
            if st >= 400:
                self.network_failures.append(f"HTTP {st} {resp.get('url', '')}")

    def call(self, method: str, params=None):
        mid = self.mid
        self.mid += 1
        ws_send(self.sock, json.dumps({"id": mid, "method": method, "params": params or {}}))
        while True:
            msg = json.loads(ws_recv(self.sock))
            if msg.get("id") == mid:
                if "error" in msg:
                    raise RuntimeError(f"CDP {method} error: {msg['error']}")
                return msg.get("result", {})
            self._rec(msg)

    def eval_js(self, expr: str):
        res = self.call("Runtime.evaluate", {"expression": expr, "awaitPromise": True, "returnByValue": True})
        if "exceptionDetails" in res:
            raise RuntimeError(f"JS exception: {json.dumps(res['exceptionDetails'])}")
        return res.get("result", {}).get("value")

    def wait_for(self, expr: str):
        deadline = time.time() + timeout_s
        while time.time() < deadline:
            if self.eval_js(expr):
                return True
            time.sleep(0.1)
        return False

DOM_SCRIPT = """(() => {
  const INTERACTIVE = new Set(['button','input','select','textarea','details','summary','a']);
  const MODALS = new Set(['dialog']);
  const ROLES = new Set(['button','switch','checkbox','menuitem','menuitemcheckbox','menuitemradio','link','tab','combobox','slider','radio']);
  const MODAL_ROLES = new Set(['dialog','alertdialog','menu']);
  const results = [];
  function isVisible(el) {
    if (el.hidden) return false;
    const st = getComputedStyle(el);
    if (st.display === 'none' || st.visibility === 'hidden') return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }
  function isFocusable(el) {
    if (el.hasAttribute('disabled') || el.getAttribute('aria-disabled') === 'true') return false;
    const ti = el.getAttribute('tabindex');
    if (ti !== null) return Number(ti) >= 0;
    return typeof el.tabIndex === 'number' && el.tabIndex >= 0;
  }
  for (const el of document.querySelectorAll('*')) {
    const tag = el.tagName.toLowerCase();
    const role = (el.getAttribute('role') || '').toLowerCase();
    const testid = el.getAttribute('data-testid') || '';
    const isModal = MODALS.has(tag) || MODAL_ROLES.has(role);
    const isAnchor = tag === 'a';
    const href = el.getAttribute('href') || '';
    const isHiddenInput = tag === 'input' && (el.getAttribute('type') || '').toLowerCase() === 'hidden';
    const isCtrl = !isHiddenInput && ((INTERACTIVE.has(tag) && (!isAnchor || Boolean(href) || ROLES.has(role))) || ROLES.has(role) || el.getAttribute('tabindex') === '0');
    if (!(isModal || isCtrl)) continue;
    const visible = isVisible(el);
    if (!visible && !(isModal && el.hasAttribute('open'))) continue;
    const aria = (el.getAttribute('aria-label') || '').trim();
    const title = (el.getAttribute('title') || '').trim();
    const text = (el.textContent || '').replace(/\\s+/g, ' ').trim().slice(0, 80);
    const label = aria || title || el.getAttribute('placeholder') || text || testid || el.id || tag;
    results.push({
      tag, role, label: String(label).slice(0, 80), id: el.id || '',
      testid, aria_label: aria, title, href,
      classes: Array.from(el.classList || []).sort(),
      is_modal: isModal, visible, focusable: isFocusable(el),
    });
  }
  return results;
})()"""

def match_static(el):
    tid = el.get("testid") or ""
    eid = el.get("id") or ""
    aria = el.get("aria_label") or ""
    title = el.get("title") or ""
    lbl = (el.get("label") or "").lower()
    pool = static_map["modals"] if el.get("is_modal") else (static_map["actions"] + static_map["views"])
    for item in pool:
        sel = item.get("selectors") or {}
        if tid and sel.get("testid") == tid:
            return item["id"]
        if tid and sel.get("testid_prefix") and tid.startswith(sel["testid_prefix"]):
            return item["id"]
        if eid and sel.get("id") == eid:
            return item["id"]
        if aria and sel.get("aria_label") == aria:
            return item["id"]
        if title and sel.get("title") == title:
            return item["id"]
        if lbl and len(lbl) >= 4 and (item.get("label") or "").lower() == lbl:
            return item["id"]
    return None

tmp_root = pathlib.Path(tempfile.mkdtemp(prefix="mud_map_cdp_"))
server_proc = None
chrome_proc = None
server_log = None
try:
    if not base_url:
        home_dir = tmp_root / "home"
        for sub in (".config", ".local/share", ".cache"):
            (home_dir / sub).mkdir(parents=True, exist_ok=True)
        env = os.environ.copy()
        env["HOME"] = str(home_dir)
        env["XDG_CONFIG_HOME"] = str(home_dir / ".config")
        env["XDG_DATA_HOME"] = str(home_dir / ".local/share")
        env["XDG_CACHE_HOME"] = str(home_dir / ".cache")
        env["MUDROOM_DISABLE_KEYCHAIN"] = "1"
        src_dir = tmp_root / "photos"
        src_dir.mkdir(parents=True, exist_ok=True)
        (src_dir / "IMG_001.png").write_bytes(make_png(160, 120))
        (src_dir / "IMG_002.png").write_bytes(make_png(160, 120))
        server_log = (tmp_root / "harness.stderr.log").open("w", encoding="utf-8")
        server_proc = subprocess.Popen(
            [harness_bin, "--bind", "127.0.0.1", "--port", "0", "--web-dir", str(root / "web"), "--no-config", "--json"],
            env=env, stdout=subprocess.PIPE, stderr=server_log, text=True,
        )
        ready_line = server_proc.stdout.readline()
        if not ready_line:
            raise RuntimeError("ui_e2e_harness exited before emitting ready JSON")
        ready = json.loads(ready_line)
        base_url = ready["url"].rstrip("/")
        lib_path = str(tmp_root / "library.sqlite")
        for api_path, payload in [
            ("/api/library/init", {"path": lib_path}),
            ("/api/library/import", {"path": lib_path, "source_path": str(src_dir), "format": "folder"}),
        ]:
            rq = urllib.request.Request(
                f"{base_url}{api_path}",
                data=json.dumps(payload).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(rq, timeout=15) as r:
                r.read()

    prof_dir = tmp_root / "chrome_profile"
    prof_dir.mkdir(parents=True, exist_ok=True)
    chrome_env = os.environ.copy()
    chrome_env["TMPDIR"] = str(tmp_root)
    chrome_proc = subprocess.Popen(
        [
            chrome_bin, "--headless=new", "--no-sandbox", "--disable-gpu",
            "--remote-debugging-port=0", f"--user-data-dir={prof_dir}",
            "--no-first-run", "--no-default-browser-check", "about:blank",
        ],
        env=chrome_env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
    )
    ws_url = None
    deadline = time.time() + 15.0
    while time.time() < deadline:
        line = chrome_proc.stderr.readline()
        if not line:
            break
        if "DevTools listening on " in line:
            ws_url = line.split("DevTools listening on ", 1)[1].strip()
            break
    if not ws_url:
        raise RuntimeError("Chrome failed to emit DevTools WebSocket URL")
    def _drain(stream):
        try:
            for _ in stream:
                pass
        except Exception:
            pass
    threading.Thread(target=_drain, args=(chrome_proc.stderr,), daemon=True).start()

    host_port = ws_url[5:].split("/", 1)[0]
    targets = json.loads(urllib.request.urlopen(f"http://{host_port}/json/list", timeout=5).read())
    page_ws = next(t["webSocketDebuggerUrl"] for t in targets if t.get("type") == "page")
    cdp = Cdp(page_ws)
    cdp.call("Page.enable")
    cdp.call("Runtime.enable")
    cdp.call("Network.enable")
    cdp.call("Emulation.setEmulatedMedia", {"features": [{"name": "prefers-color-scheme", "value": scheme}]})

    vp0 = viewports[0]
    cdp.call("Emulation.setDeviceMetricsOverride", {
        "width": vp0["width"], "height": vp0["height"], "deviceScaleFactor": 1, "mobile": bool(vp0["mobile"])
    })
    cdp.call("Page.navigate", {"url": base_url})
    cdp.wait_for("Boolean(document.getElementById('app-main'))")
    time.sleep(0.5)

    def goto_view(vname: str):
        if vname == "catalog":
            cdp.eval_js("(() => { const b = document.querySelector('[data-testid=\"backoffice-close-btn\"]'); if (b) b.click(); const d = document.querySelector('[data-testid=\"detail-back-btn\"]'); if (d) d.click(); const a = document.querySelector('[data-testid=\"catalog-all-photos-btn\"]'); if (a) a.click(); })()")
            return cdp.wait_for("Boolean(document.querySelector('[data-testid=\"view-catalog\"]'))")
        if vname == "edit":
            goto_view("catalog")
            cdp.eval_js("(() => { const t = document.querySelector('[data-testid=\"catalog-inspector-toggle\"]'); if (t && !document.querySelector('[data-testid=\"catalog-inspector\"]')) t.click(); })()")
            cdp.wait_for("Boolean(document.querySelector('[data-testid=\"inspector-open-edit-btn\"]') || document.querySelector('[data-testid=\"catalog-contact-grid\"] .tile'))")
            cdp.eval_js("(() => { const b = document.querySelector('[data-testid=\"inspector-open-edit-btn\"]'); if (b) b.click(); else document.querySelector('[data-testid=\"catalog-contact-grid\"] .tile')?.click(); })()")
            return cdp.wait_for("Boolean(document.querySelector('[data-testid=\"view-edit\"]'))")
        if vname == "people":
            goto_view("catalog")
            cdp.eval_js("document.querySelector('[data-testid=\"people-manage-btn\"]')?.click()")
            return cdp.wait_for("Boolean(document.querySelector('[data-testid=\"view-people\"]'))")
        if vname == "settings":
            cdp.eval_js("if (!document.querySelector('[data-testid=\"backoffice-sheet\"]')) document.querySelector('[data-testid=\"nav-settings\"]')?.click()")
            return cdp.wait_for("Boolean(document.querySelector('[data-testid=\"backoffice-sheet\"]'))")
        return False

    view_names = ["catalog", "edit", "people", "settings"]
    if filter_terms:
        matched_views = [v for v in view_names if any(t in v for t in filter_terms)]
        if not matched_views:
            raise RuntimeError(f"--filter matched none of {view_names}")
        view_names = matched_views

    views_crawled = []
    runtime_only = []
    verified_ids = set()
    total_live = 0
    matched_live = 0

    if do_live:
        for vn in view_names:
            try:
                mounted = goto_view(vn)
                time.sleep(0.2)
                raw = cdp.eval_js(DOM_SCRIPT) or []
                v_matched = 0
                v_ro = 0
                v_modals = 0
                for el in raw:
                    total_live += 1
                    if el.get("is_modal"):
                        v_modals += 1
                    mid = match_static(el)
                    el_out = dict(el)
                    el_out["view"] = vn
                    el_out["matched_static_id"] = mid
                    if mid:
                        matched_live += 1
                        v_matched += 1
                        verified_ids.add(mid)
                    else:
                        v_ro += 1
                        runtime_only.append(el_out)
                views_crawled.append({
                    "view": vn, "mounted": bool(mounted),
                    "total_elements": len(raw), "matched_elements": v_matched,
                    "runtime_only_elements": v_ro, "modals_observed": v_modals,
                })
            except Exception as exc:
                views_crawled.append({
                    "view": vn, "mounted": False,
                    "total_elements": 0, "matched_elements": 0,
                    "runtime_only_elements": 0, "modals_observed": 0,
                    "error": str(exc),
                })

    gallery_path = None
    shots = []
    if do_screenshots and out_dir is not None:
        shots_dir = out_dir / "screenshots"
        shots_dir.mkdir(parents=True, exist_ok=True)
        for vp in viewports:
            cdp.call("Emulation.setDeviceMetricsOverride", {
                "width": vp["width"], "height": vp["height"], "deviceScaleFactor": 1, "mobile": bool(vp["mobile"])
            })
            for vn in view_names:
                goto_view(vn)
                time.sleep(0.25)
                shot_name = f"{vn}_{vp['name']}.png"
                png_b64 = cdp.call("Page.captureScreenshot", {"format": "png"}).get("data", "")
                png_bytes = base64.b64decode(png_b64) if png_b64 else b""
                (shots_dir / shot_name).write_bytes(png_bytes)
                shots.append({
                    "view": vn, "viewport": vp["name"],
                    "file": f"screenshots/{shot_name}", "bytes": len(png_bytes),
                })
        cards = "\n".join(
            f'<div class="card"><header><strong>{html.escape(s["view"])}</strong> ({html.escape(s["viewport"])})</header><img src="{html.escape(s["file"], quote=True)}" alt="{html.escape(s["view"], quote=True)}"></div>'
            for s in shots
        )
        gallery_file = out_dir / "index.html"
        gallery_file.write_text(
            f"<!doctype html><html><head><meta charset='utf-8'><title>Mudroom Map Gallery</title>"
            f"<style>body{{font-family:system-ui;background:#111;color:#eee;margin:20px}}"
            f".grid{{display:grid;grid-template-columns:repeat(auto-fill,minmax(360px,1fr));gap:16px}}"
            f".card{{background:#1c1c1f;border:1px solid #333;border-radius:8px;overflow:hidden}}"
            f".card header{{padding:8px 12px;border-bottom:1px solid #333}}.card img{{width:100%;display:block}}</style>"
            f"</head><body><h1>Mudroom Map Screenshots ({len(shots)})</h1><div class='grid'>{cards}</div></body></html>\n",
            encoding="utf-8",
        )
        (out_dir / "screenshots.json").write_text(json.dumps({"shots": shots}, indent=2) + "\n", encoding="utf-8")
        gallery_path = str(gallery_file)

    out_payload = {
        "live": {
            "mode": "url" if req.get("url") else "harness",
            "viewport": vp0["name"],
            "views_crawled": views_crawled,
            "total_live_elements": total_live,
            "matched_live_elements": matched_live,
            "verified_static_ids": len(verified_ids),
            "runtime_only_count": len(runtime_only),
            "runtime_only": runtime_only,
            "console_errors": cdp.console_errors,
            "network_failures": cdp.network_failures,
        } if do_live else None,
        "verified_ids": sorted(verified_ids),
        "gallery": gallery_path,
        "screenshot_count": len(shots),
    }
    print(json.dumps(out_payload))
finally:
    for proc in (chrome_proc, server_proc):
        if proc and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
    for proc in (chrome_proc, server_proc):
        if proc:
            for stream in (proc.stdout, proc.stderr):
                if stream:
                    try:
                        stream.close()
                    except Exception:
                        pass
    if server_log:
        try:
            server_log.close()
        except Exception:
            pass
    import shutil
    shutil.rmtree(tmp_root, ignore_errors=True)
"#;

#[derive(Debug, Deserialize)]
struct PyCdpResponse {
    live: Option<LiveCrawlReport>,
    verified_ids: Vec<String>,
    gallery: Option<String>,
    screenshot_count: usize,
}

#[derive(Debug, Serialize)]
struct ViewportSpec {
    name: String,
    width: u32,
    height: u32,
    mobile: bool,
}

fn parse_viewports(raw: Option<&str>) -> Result<Vec<ViewportSpec>> {
    let spec = raw.unwrap_or(DEFAULT_VIEWPORTS).trim();
    if spec.is_empty() {
        bail!("--viewports must not be empty");
    }
    let mut out = Vec::new();
    for tok in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Some((w_s, h_s)) = tok.split_once(['x', 'X']) else {
            bail!("invalid viewport '{tok}' (expected WxH)");
        };
        let width: u32 = w_s
            .parse()
            .with_context(|| format!("viewport width '{w_s}'"))?;
        let height: u32 = h_s
            .parse()
            .with_context(|| format!("viewport height '{h_s}'"))?;
        if width == 0 || height == 0 {
            bail!("invalid viewport '{tok}' (width and height must be > 0)");
        }
        out.push(ViewportSpec {
            name: format!("{width}x{height}"),
            width,
            height,
            mobile: width < 768,
        });
    }
    if out.is_empty() {
        bail!("--viewports must contain at least one WxH entry");
    }
    Ok(out)
}

fn find_chrome_bin(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        bail!("--chrome {} does not exist", p.display());
    }
    for cand in [
        "/opt/google/chrome/chrome",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ] {
        let p = Path::new(cand);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
    }
    if let Ok(out) = Command::new("which").arg("google-chrome").output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !s.is_empty() {
            return Ok(PathBuf::from(s));
        }
    }
    bail!("Chrome/Chromium binary not found (pass --chrome <PATH>)");
}

fn ensure_ui_e2e_harness(root: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(env_p) = env::var("UI_E2E_HARNESS_BIN")
        && !env_p.trim().is_empty()
    {
        return Ok(PathBuf::from(env_p));
    }
    let out = Command::new("cargo")
        .arg("build")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(root.join("Cargo.toml"))
        .args([
            "-p",
            "mudroom-server",
            "--example",
            "ui_e2e_harness",
            "--message-format=json",
        ])
        .output()
        .context("build mudroom-server ui_e2e_harness")?;
    if !out.status.success() {
        bail!(
            "failed to build ui_e2e_harness: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
            && val["reason"] == "compiler-artifact"
            && val["target"]["name"] == "ui_e2e_harness"
            && let Some(exe) = val["executable"].as_str()
        {
            return Ok(PathBuf::from(exe));
        }
    }
    bail!("unable to locate built ui_e2e_harness executable");
}

fn run_cdp_surface(root: &Path, map: &MapReport, args: &MapArgs) -> Result<CdpOutcome> {
    let chrome_bin = find_chrome_bin(args.chrome.as_deref())?;
    let harness_bin = if args.url.is_none() {
        Some(ensure_ui_e2e_harness(root, args.harness_bin.as_deref())?)
    } else {
        None
    };
    let viewports = parse_viewports(args.viewports.as_deref())?;
    let scheme = args.scheme.unwrap_or(MapScheme::Dark).as_str();

    let payload = serde_json::json!({
        "root": to_posix(root),
        "chrome_bin": to_posix(&chrome_bin),
        "harness_bin": harness_bin.as_ref().map(|p| to_posix(p)),
        "url": args.url,
        "live": args.live,
        "screenshots": args.screenshots,
        "out_dir": args.out.as_ref().map(|p| to_posix(p)),
        "viewports": viewports,
        "scheme": scheme,
        "filter": args.filter,
        "timeout_ms": args.timeout_ms.unwrap_or(DEFAULT_CDP_TIMEOUT_MS),
        "map": map,
    });

    let mut req_tmp = tempfile::NamedTempFile::new()?;
    req_tmp.write_all(serde_json::to_string(&payload)?.as_bytes())?;
    req_tmp.flush()?;

    let mut py_tmp = tempfile::NamedTempFile::new()?;
    py_tmp.write_all(CDP_RUNNER_PY.as_bytes())?;
    py_tmp.flush()?;

    let out = Command::new("python3")
        .arg(py_tmp.path())
        .arg(req_tmp.path())
        .stdin(Stdio::null())
        .output()
        .context("execute Python Chrome CDP crawler")?;
    if !out.status.success() {
        bail!(
            "Chrome CDP run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let parsed: PyCdpResponse = serde_json::from_slice(&out.stdout)
        .with_context(|| format!("parse CDP output: {}", String::from_utf8_lossy(&out.stdout)))?;

    let verified_set: BTreeSet<String> = parsed.verified_ids.into_iter().collect();
    let mut updated = map.clone();
    for v in &mut updated.views {
        if verified_set.contains(&v.id) {
            v.live_verified = Some(true);
        }
    }
    for m in &mut updated.modals {
        if verified_set.contains(&m.id) {
            m.live_verified = Some(true);
        }
    }
    for a in &mut updated.actions {
        if verified_set.contains(&a.id) {
            a.live_verified = Some(true);
        }
    }
    updated.live = parsed.live;

    Ok(CdpOutcome {
        map: updated,
        gallery: parsed.gallery,
        screenshot_count: parsed.screenshot_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_extracts_views_modals_endpoints_and_actions_deterministically() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("web/src/views")).unwrap();
        fs::create_dir_all(root.join("crates/mudroom-server/src")).unwrap();
        fs::create_dir_all(root.join("crates/mudroom-desktop/src")).unwrap();
        fs::create_dir_all(root.join("verifiers")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(
            root.join("web/index.html"),
            r#"<button id="settings-gear-btn" type="button" data-testid="nav-settings" aria-label="Settings"></button>"#,
        )
        .unwrap();
        fs::write(
            root.join("web/src/app.js"),
            r#"const VIEW_LOADERS = { catalog: () => import('./views/catalog.js') };"#,
        )
        .unwrap();
        fs::write(
            root.join("web/src/views/catalog.js"),
            r#"export function render() { openModal('Confirm Delete', { testId: 'confirm-modal' }); return el('button', { 'data-testid': 'save-btn', onClick: () => {} }, 'Save'); }"#,
        )
        .unwrap();
        fs::write(
            root.join("crates/mudroom-server/src/ui.rs"),
            r#"fn dispatch(m: ApiMethod, p: &str) { match (m, p) { (ApiMethod::Get, "/api/config") => Some(handle_cfg()), _ => None } }"#,
        )
        .unwrap();
        fs::write(
            root.join("crates/mudroom-desktop/src/app.rs"),
            "#[tauri::command]\nasync fn api_request() {}\n",
        )
        .unwrap();

        let first = extract_surface(root, ".").unwrap();
        let second = extract_surface(root, ".").unwrap();
        assert_eq!(
            serde_json::to_string(&first.map).unwrap(),
            serde_json::to_string(&second.map).unwrap()
        );
        assert!(first.map.views.iter().any(|v| v.name == "catalog"));
        assert!(first.map.modals.iter().any(|m| m.label == "Confirm Delete"));
        assert!(
            first
                .map
                .endpoints
                .iter()
                .any(|e| e.method == "GET" && e.path == "/api/config")
        );
        assert!(
            first
                .map
                .endpoints
                .iter()
                .any(|e| e.subtype == "tauri_ipc" && e.path == "tauri://api_request")
        );
        assert!(
            first.map.actions.iter().any(|a| a
                .selectors
                .as_ref()
                .and_then(|s| s.testid.as_deref())
                == Some("save-btn"))
        );
    }

    #[test]
    fn map_coverage_evaluates_direct_tests_and_ratchet_is_monotonic() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("web/src/views")).unwrap();
        fs::create_dir_all(root.join("crates/mudroom-server/src")).unwrap();
        fs::create_dir_all(root.join("verifiers")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(
            root.join("web/src/views/catalog.js"),
            r#"el('button', { 'data-testid': 'covered-btn', onClick: () => {} }, 'Covered');
               el('button', { 'data-testid': 'missing-btn', onClick: () => {} }, 'Missing');"#,
        )
        .unwrap();
        fs::write(
            root.join("crates/mudroom-server/src/ui.rs"),
            r#"fn d() { match (m, p) { (ApiMethod::Get, "/api/health") => Some(handle_health()), (ApiMethod::Post, "/api/uncovered") => Some(handle_uncov()), _ => None } }
#[cfg(test)]
mod tests {
    #[test]
    fn test_health() {
        let _ = (ApiMethod::Get, "/api/health");
    }
}"#,
        )
        .unwrap();
        fs::write(
            root.join("verifiers/test_ui_e2e.sh"),
            r#"cdp.click('[data-testid="covered-btn"]')"#,
        )
        .unwrap();

        let ctx = extract_surface(root, ".").unwrap();
        let cov = evaluate_coverage(root, &ctx, Vec::new(), Vec::new());
        let covered_btn = cov
            .items
            .iter()
            .find(|i| i.id.contains("covered-btn"))
            .unwrap();
        assert_eq!(covered_btn.status, CoverageStatus::Covered);
        let missing_btn = cov
            .items
            .iter()
            .find(|i| i.id.contains("missing-btn"))
            .unwrap();
        assert_eq!(missing_btn.status, CoverageStatus::Uncovered);

        let health_ep = cov
            .items
            .iter()
            .find(|i| i.id.contains("/api/health"))
            .unwrap();
        assert_eq!(health_ep.status, CoverageStatus::Covered);
        let uncov_ep = cov
            .items
            .iter()
            .find(|i| i.id.contains("/api/uncovered"))
            .unwrap();
        assert_eq!(uncov_ep.status, CoverageStatus::Uncovered);

        let prev_ratchet = UiCoverageRatchet {
            schema_version: 1,
            min_overall_pct: 90.0,
            min_views_pct: 100.0,
            min_modals_pct: 100.0,
            min_endpoints_pct: 80.0,
            min_actions_pct: 85.0,
            max_p0_holes: 0,
        };
        let next = compute_ratchet(Some(&prev_ratchet), &cov, false);
        assert_eq!(next.min_overall_pct, 90.0);
        assert_eq!(next.max_p0_holes, 0);

        let reset = compute_ratchet(Some(&prev_ratchet), &cov, true);
        assert_eq!(reset.min_overall_pct, cov.summary.overall.pct);
        assert_eq!(reset.max_p0_holes, cov.holes_by_priority.p0);
    }
}
