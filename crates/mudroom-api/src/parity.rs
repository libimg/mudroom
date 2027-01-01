use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use syn::{ImplItem, Item, TraitItem, Visibility};

use crate::codegen::{check_artifacts, pascal_case};
use crate::generated::MudHostClient;
use crate::js_conformance::{JsCaseInput, JsCaseResult, find_chrome_binary, run_chrome_js_suite};
use crate::mock::InProcessTransport;
use crate::spec::{ApiSpec, OpSpec};

/// Fixture file schema under `tests/conformance/*.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConformanceFile {
    pub op: String,
    pub cases: Vec<ConformanceCase>,
}

/// One conformance test case in a fixture file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConformanceCase {
    pub name: String,
    pub kind: CaseKind,
    #[serde(default)]
    pub args: Vec<serde_json::Value>,
    #[serde(default)]
    pub expected: Option<serde_json::Value>,
    #[serde(default)]
    pub expected_error_code: Option<String>,
}

/// Positive or negative conformance fixture classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseKind {
    Pass,
    Error,
}

/// Matrix cell status for `[Sig | Pass | Err]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CellStatus {
    Ok,
    Fail,
    Skip,
    Na,
}

impl CellStatus {
    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
            Self::Na => "N/A",
        }
    }
}

/// Per-runtime parity cells for one operation.
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeCells {
    pub sig: CellStatus,
    pub pass: CellStatus,
    pub err: CellStatus,
}

/// Per-operation row in the parity matrix.
#[derive(Debug, Clone, Serialize)]
pub struct OpMatrixRow {
    pub id: String,
    pub module: String,
    pub rust: RuntimeCells,
    pub js: RuntimeCells,
    pub expected_errors: Vec<String>,
    pub tested_errors_rust: Vec<String>,
    pub tested_errors_js: Vec<String>,
}

/// Options controlling `api-parity-check`.
#[derive(Debug, Clone)]
pub struct ParityOptions {
    pub run_stage_a: bool,
    pub run_stage_b: bool,
    pub min_pct: f64,
    pub require_chrome: bool,
}

impl Default for ParityOptions {
    fn default() -> Self {
        Self {
            run_stage_a: true,
            run_stage_b: true,
            min_pct: 100.0,
            require_chrome: false,
        }
    }
}

/// Complete machine-readable parity report emitted by `api-parity-check`.
#[derive(Debug, Clone, Serialize)]
pub struct ParityReport {
    pub schema: String,
    pub status: String,
    pub ops_total: usize,
    pub error_codes_total: usize,
    pub cases_total: usize,
    pub js_runtime: String,
    pub cells_passed: usize,
    pub cells_total: usize,
    pub parity_pct: f64,
    pub min_pct: f64,
    pub rows: Vec<OpMatrixRow>,
    pub failures: Vec<String>,
}

/// Runs Stage A, Stage B, and Stage C parity verification against `root`.
pub fn run_parity_check(
    root: &Path,
    spec_rel: &Path,
    opts: &ParityOptions,
) -> anyhow::Result<ParityReport> {
    let spec_path = if spec_rel.is_absolute() {
        spec_rel.to_path_buf()
    } else {
        root.join(spec_rel)
    };
    let spec = ApiSpec::from_file(&spec_path)?;

    let mut failures = Vec::new();
    let mut rust_sigs: BTreeMap<String, CellStatus> = BTreeMap::new();
    let mut js_sigs: BTreeMap<String, CellStatus> = BTreeMap::new();

    // --- Stage A: Codegen freshness + syn AST bidirectional check + structural JS/.d.ts check ---
    if opts.run_stage_a {
        if let Err(err) = check_artifacts(&spec, root) {
            failures.push(format!("Stage A codegen --check: {err}"));
        }
        check_rust_ast_surface(root, &spec, &mut rust_sigs, &mut failures);
        check_js_structural_surface(root, &spec, &mut js_sigs, &mut failures);
    } else {
        for op in &spec.op {
            rust_sigs.insert(op.id.clone(), CellStatus::Skip);
            js_sigs.insert(op.id.clone(), CellStatus::Skip);
        }
    }

    // --- Load conformance fixtures & build Stage B cases ---
    let mut loaded_fixtures: Vec<(&OpSpec, ConformanceFile)> = Vec::new();
    let mut referenced_files: BTreeSet<String> = BTreeSet::new();

    for op in &spec.op {
        let mut combined_cases = Vec::new();
        for rel in &op.conformance {
            referenced_files.insert(rel.clone());
            let fpath = root.join(rel);
            let raw = match std::fs::read_to_string(&fpath) {
                Ok(s) => s,
                Err(err) => {
                    failures.push(format!("missing conformance fixture `{rel}`: {err}"));
                    continue;
                }
            };
            match serde_json::from_str::<ConformanceFile>(&raw) {
                Ok(cf) => {
                    if cf.op != op.id {
                        failures.push(format!(
                            "fixture `{rel}` declares op `{}`, expected `{}`",
                            cf.op, op.id
                        ));
                    }
                    combined_cases.extend(cf.cases);
                }
                Err(err) => {
                    failures.push(format!("invalid JSON in fixture `{rel}`: {err}"));
                }
            }
        }
        loaded_fixtures.push((
            op,
            ConformanceFile {
                op: op.id.clone(),
                cases: combined_cases,
            },
        ));
    }

    // Reject orphaned conformance files under tests/conformance/*.json
    let conf_dir = root.join("tests/conformance");
    if conf_dir.is_dir()
        && let Ok(entries) = std::fs::read_dir(&conf_dir)
    {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json") {
                let rel = format!(
                    "tests/conformance/{}",
                    p.file_name().and_then(|n| n.to_str()).unwrap_or_default()
                );
                if !referenced_files.contains(&rel) {
                    failures.push(format!(
                        "orphaned conformance fixture `{rel}` is not referenced by api/api-spec.toml"
                    ));
                }
            }
        }
    }

    // --- Stage B: Rust conformance execution + optional Chrome V8 JS execution ---
    let mut rust_pass_ok: BTreeMap<String, bool> = BTreeMap::new();
    let mut rust_err_tested: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut rust_err_failed: BTreeSet<String> = BTreeSet::new();
    let mut rust_outputs: BTreeMap<String, Result<serde_json::Value, String>> = BTreeMap::new();
    let mut js_inputs: Vec<JsCaseInput> = Vec::new();
    let mut cases_total = 0usize;

    let client = MudHostClient::new(InProcessTransport::new());

    if opts.run_stage_b {
        for (op, cf) in &loaded_fixtures {
            if cf.cases.is_empty() {
                rust_pass_ok.insert(op.id.clone(), false);
                if !op.errors.is_empty() {
                    rust_err_failed.insert(op.id.clone());
                }
                failures.push(format!("op `{}` has 0 conformance cases", op.id));
                continue;
            }
            let mut op_pass_count = 0usize;
            let mut op_pass_ok = true;

            for case in &cf.cases {
                cases_total += 1;
                let case_key = format!("{}::{}", op.id, case.name);
                js_inputs.push(JsCaseInput {
                    case_key: case_key.clone(),
                    op_id: op.id.clone(),
                    js_path: op.js.clone(),
                    args: case.args.clone(),
                });

                let res = client.call_op_from_args_json(&op.id, &case.args);
                match case.kind {
                    CaseKind::Pass => {
                        op_pass_count += 1;
                        match res {
                            Ok(actual) => {
                                if let Some(exp) = &case.expected
                                    && !json_approx_eq(&actual, exp)
                                {
                                    op_pass_ok = false;
                                    failures.push(format!(
                                        "Rust conformance `{case_key}` output mismatch:\n  expected: {exp}\n  actual:   {actual}"
                                    ));
                                }
                                rust_outputs.insert(case_key, Ok(actual));
                            }
                            Err(err) => {
                                op_pass_ok = false;
                                failures.push(format!(
                                    "Rust conformance `{case_key}` expected pass, got error: {err}"
                                ));
                                rust_outputs.insert(case_key, Err(err.code.as_str().to_string()));
                            }
                        }
                    }
                    CaseKind::Error => {
                        let Some(exp_code) = case.expected_error_code.as_deref() else {
                            rust_err_failed.insert(op.id.clone());
                            failures.push(format!(
                                "fixture `{case_key}` kind=error missing expected_error_code"
                            ));
                            continue;
                        };
                        match res {
                            Ok(val) => {
                                rust_err_failed.insert(op.id.clone());
                                failures.push(format!(
                                    "Rust conformance `{case_key}` expected error `{exp_code}`, got Ok({val})"
                                ));
                                rust_outputs.insert(case_key, Ok(val));
                            }
                            Err(err) => {
                                let actual_code = err.code.as_str().to_string();
                                if actual_code != exp_code {
                                    rust_err_failed.insert(op.id.clone());
                                    failures.push(format!(
                                        "Rust conformance `{case_key}` expected error `{exp_code}`, got `{actual_code}`"
                                    ));
                                } else {
                                    rust_err_tested
                                        .entry(op.id.clone())
                                        .or_default()
                                        .insert(actual_code.clone());
                                }
                                rust_outputs.insert(case_key, Err(actual_code));
                            }
                        }
                    }
                }
            }

            if op_pass_count == 0 {
                op_pass_ok = false;
                failures.push(format!(
                    "op `{}` has no positive (pass) conformance case",
                    op.id
                ));
            }
            rust_pass_ok.insert(op.id.clone(), op_pass_ok);

            let tested = rust_err_tested.get(&op.id);
            for required_err in &op.errors {
                if !tested.is_some_and(|set| set.contains(required_err)) {
                    rust_err_failed.insert(op.id.clone());
                    failures.push(format!(
                        "op `{}` missing Rust conformance error case for `{required_err}`",
                        op.id
                    ));
                }
            }
        }
    }

    // Chrome V8 live JS validation + Stage B conformance
    let chrome_bin = find_chrome_binary();
    let mut js_runtime_label = "structural_only".to_string();
    let mut js_pass_ok: BTreeMap<String, bool> = BTreeMap::new();
    let mut js_err_tested: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut js_err_failed: BTreeSet<String> = BTreeSet::new();

    if let Some(chrome) = chrome_bin {
        match run_chrome_js_suite(&chrome, root, &spec, &js_inputs) {
            Ok(chrome_rep) => {
                js_runtime_label = "chrome_v8".to_string();
                if let Some(imp_err) = &chrome_rep.import_error {
                    failures.push(format!("Chrome V8 ES module import failed: {imp_err}"));
                }

                // Verify Stage A Chrome exports match spec 1:1
                if opts.run_stage_a {
                    let expected_mud: Vec<String> = spec
                        .op
                        .iter()
                        .filter(|op| op.js.starts_with("mud."))
                        .map(|op| op.id.clone())
                        .collect();
                    let expected_img: Vec<String> = spec
                        .op
                        .iter()
                        .filter(|op| op.js.starts_with("img."))
                        .map(|op| op.id.clone())
                        .collect();
                    let mut exp_mud_sorted = expected_mud;
                    exp_mud_sorted.sort();
                    let mut exp_img_sorted = expected_img;
                    exp_img_sorted.sort();

                    if chrome_rep.mud_exports != exp_mud_sorted {
                        failures.push(format!(
                            "Chrome V8 sdk/js/mud.js __mud_exports__ mismatch:\n  expected: {:?}\n  actual:   {:?}",
                            exp_mud_sorted, chrome_rep.mud_exports
                        ));
                    }
                    if chrome_rep.img_exports != exp_img_sorted {
                        failures.push(format!(
                            "Chrome V8 sdk/js/img.js __mud_exports__ mismatch:\n  expected: {:?}\n  actual:   {:?}",
                            exp_img_sorted, chrome_rep.img_exports
                        ));
                    }
                    let expected_mud_top: BTreeSet<&str> = spec
                        .op
                        .iter()
                        .filter_map(|op| op.js.strip_prefix("mud."))
                        .map(|rest| rest.split('.').next().unwrap_or(rest))
                        .chain(["HostRpcError", "__mud_exports__"])
                        .collect();
                    let actual_mud_top: BTreeSet<&str> =
                        chrome_rep.mud_top_keys.iter().map(String::as_str).collect();
                    if actual_mud_top != expected_mud_top {
                        failures.push(format!(
                            "Chrome V8 sdk/js/mud.js top-level exports mismatch:\n  expected: {:?}\n  actual:   {:?}",
                            expected_mud_top, actual_mud_top
                        ));
                    }
                    let expected_img_top: BTreeSet<&str> = spec
                        .op
                        .iter()
                        .filter_map(|op| op.js.strip_prefix("img."))
                        .map(|rest| rest.split('.').next().unwrap_or(rest))
                        .chain(["HostRpcError", "__mud_exports__"])
                        .collect();
                    let actual_img_top: BTreeSet<&str> =
                        chrome_rep.img_top_keys.iter().map(String::as_str).collect();
                    if actual_img_top != expected_img_top {
                        failures.push(format!(
                            "Chrome V8 sdk/js/img.js top-level exports mismatch:\n  expected: {:?}\n  actual:   {:?}",
                            expected_img_top, actual_img_top
                        ));
                    }
                    if !chrome_rep.shared_error_class_ok {
                        failures.push(
                            "Chrome V8: img.* HostRpcError is not instanceof mud.HostRpcError"
                                .to_string(),
                        );
                    }
                    if !chrome_rep.mud_host_call_smoke_ok {
                        failures.push(
                            "Chrome V8: globalThis.__mudHostCall transport smoke test failed"
                                .to_string(),
                        );
                    }
                    for op in &spec.op {
                        if !chrome_rep
                            .namespace_ok
                            .get(&op.id)
                            .copied()
                            .unwrap_or(false)
                        {
                            js_sigs.insert(op.id.clone(), CellStatus::Fail);
                            failures.push(format!(
                                "Chrome V8 JS export missing callable function at `{}` for `{}`",
                                op.js, op.id
                            ));
                        }
                    }
                }

                // Verify Stage B Chrome V8 results against Rust outputs 1:1
                if opts.run_stage_b {
                    let by_key: BTreeMap<String, JsCaseResult> = chrome_rep
                        .case_results
                        .into_iter()
                        .map(|r| (r.case_key.clone(), r))
                        .collect();

                    for (op, cf) in &loaded_fixtures {
                        let mut op_js_pass = cf.cases.iter().any(|c| c.kind == CaseKind::Pass);
                        if cf.cases.is_empty() && !op.errors.is_empty() {
                            js_err_failed.insert(op.id.clone());
                        }
                        for case in &cf.cases {
                            let case_key = format!("{}::{}", op.id, case.name);
                            let Some(js_res) = by_key.get(&case_key) else {
                                if case.kind == CaseKind::Pass {
                                    op_js_pass = false;
                                } else {
                                    js_err_failed.insert(op.id.clone());
                                }
                                failures.push(format!(
                                    "Chrome V8 missing result for conformance case `{case_key}`"
                                ));
                                continue;
                            };

                            match case.kind {
                                CaseKind::Pass => {
                                    if !js_res.ok {
                                        op_js_pass = false;
                                        failures.push(format!(
                                            "Chrome V8 JS `{case_key}` failed ({:?}: {:?})",
                                            js_res.error_code, js_res.error_message
                                        ));
                                        continue;
                                    }
                                    let js_val =
                                        js_res.result.as_ref().unwrap_or(&serde_json::Value::Null);
                                    if let Some(Ok(rust_val)) = rust_outputs.get(&case_key)
                                        && !json_approx_eq(js_val, rust_val)
                                    {
                                        op_js_pass = false;
                                        failures.push(format!(
                                            "Rust<->JS parity mismatch on `{case_key}`:\n  rust: {rust_val}\n  js:   {js_val}"
                                        ));
                                    }
                                }
                                CaseKind::Error => {
                                    let exp_code =
                                        case.expected_error_code.as_deref().unwrap_or("");
                                    if js_res.ok {
                                        js_err_failed.insert(op.id.clone());
                                        failures.push(format!(
                                            "Chrome V8 JS `{case_key}` expected error `{exp_code}`, succeeded with {:?}",
                                            js_res.result
                                        ));
                                    } else {
                                        let js_code = js_res
                                            .error_code
                                            .as_deref()
                                            .unwrap_or("INTERNAL_ERROR");
                                        if js_code != exp_code {
                                            js_err_failed.insert(op.id.clone());
                                            failures.push(format!(
                                                "Chrome V8 JS `{case_key}` expected error `{exp_code}`, got `{js_code}`"
                                            ));
                                        } else {
                                            js_err_tested
                                                .entry(op.id.clone())
                                                .or_default()
                                                .insert(js_code.to_string());
                                        }
                                        if let Some(Err(rust_code)) = rust_outputs.get(&case_key)
                                            && rust_code != js_code
                                        {
                                            js_err_failed.insert(op.id.clone());
                                            failures.push(format!(
                                                "Rust<->JS error parity mismatch on `{case_key}`: rust `{rust_code}` vs js `{js_code}`"
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        js_pass_ok.insert(op.id.clone(), op_js_pass);
                        let tested = js_err_tested.get(&op.id);
                        for required_err in &op.errors {
                            if !tested.is_some_and(|set| set.contains(required_err)) {
                                js_err_failed.insert(op.id.clone());
                                failures.push(format!(
                                    "op `{}` missing JS conformance error case for `{required_err}`",
                                    op.id
                                ));
                            }
                        }
                    }
                }
            }
            Err(err) => {
                failures.push(format!("Chrome V8 conformance runner failed: {err}"));
            }
        }
    } else if opts.require_chrome {
        failures
            .push("headless Chrome not found (required when --require-chrome is set)".to_string());
    }

    // --- Stage C: Build API Coverage Matrix ---
    let mut rows = Vec::with_capacity(spec.op.len());
    let mut cells_passed = 0usize;
    let mut cells_total = 0usize;

    for op in &spec.op {
        let rust_sig = rust_sigs.get(&op.id).copied().unwrap_or(CellStatus::Ok);
        let js_sig = js_sigs.get(&op.id).copied().unwrap_or(CellStatus::Ok);

        let rust_pass = if !opts.run_stage_b {
            CellStatus::Skip
        } else if rust_pass_ok.get(&op.id).copied().unwrap_or(false) {
            CellStatus::Ok
        } else {
            CellStatus::Fail
        };

        let rust_err = if op.errors.is_empty() {
            CellStatus::Na
        } else if !opts.run_stage_b {
            CellStatus::Skip
        } else if rust_err_failed.contains(&op.id) {
            CellStatus::Fail
        } else {
            CellStatus::Ok
        };

        let (js_pass, js_err) = if js_runtime_label == "chrome_v8" && opts.run_stage_b {
            let jp = if js_pass_ok.get(&op.id).copied().unwrap_or(false) {
                CellStatus::Ok
            } else {
                CellStatus::Fail
            };
            let je = if op.errors.is_empty() {
                CellStatus::Na
            } else if js_err_failed.contains(&op.id) {
                CellStatus::Fail
            } else {
                CellStatus::Ok
            };
            (jp, je)
        } else if opts.require_chrome && opts.run_stage_b {
            (
                CellStatus::Fail,
                if op.errors.is_empty() {
                    CellStatus::Na
                } else {
                    CellStatus::Fail
                },
            )
        } else {
            (
                CellStatus::Skip,
                if op.errors.is_empty() {
                    CellStatus::Na
                } else {
                    CellStatus::Skip
                },
            )
        };

        for cell in [rust_sig, rust_pass, rust_err, js_sig, js_pass, js_err] {
            if matches!(cell, CellStatus::Ok | CellStatus::Fail) {
                cells_total += 1;
                if cell == CellStatus::Ok {
                    cells_passed += 1;
                }
            }
        }

        rows.push(OpMatrixRow {
            id: op.id.clone(),
            module: op.module.clone(),
            rust: RuntimeCells {
                sig: rust_sig,
                pass: rust_pass,
                err: rust_err,
            },
            js: RuntimeCells {
                sig: js_sig,
                pass: js_pass,
                err: js_err,
            },
            expected_errors: op.errors.clone(),
            tested_errors_rust: rust_err_tested
                .get(&op.id)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default(),
            tested_errors_js: js_err_tested
                .get(&op.id)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default(),
        });
    }

    let parity_pct = if cells_total > 0 {
        ((cells_passed as f64 / cells_total as f64) * 10_000.0).round() / 100.0
    } else {
        0.0
    };

    if parity_pct + 1e-9 < opts.min_pct {
        failures.push(format!(
            "API parity {parity_pct:.2}% < required minimum {:.2}%",
            opts.min_pct
        ));
    }

    let status = if failures.is_empty() {
        "passed"
    } else {
        "failed"
    };

    Ok(ParityReport {
        schema: "mudroom.api_parity@v1".to_string(),
        status: status.to_string(),
        ops_total: spec.op.len(),
        error_codes_total: spec.error_code.len(),
        cases_total,
        js_runtime: js_runtime_label,
        cells_passed,
        cells_total,
        parity_pct,
        min_pct: opts.min_pct,
        rows,
        failures,
    })
}

/// Formats the Stage C API Coverage Matrix as a human-readable Markdown table.
pub fn format_matrix_markdown(report: &ParityReport) -> String {
    let mut s = String::new();
    s.push_str("### Mudroom Host API Parity Matrix (Rust <-> JS)\n\n");
    s.push_str("| Op | Module | Rust [Sig \\| Pass \\| Err] | JS [Sig \\| Pass \\| Err] |\n");
    s.push_str("|---|---|---|---|\n");
    for row in &report.rows {
        writeln!(
            s,
            "| `{}` | `{}` | {} \\| {} \\| {} | {} \\| {} \\| {} |",
            row.id,
            row.module,
            row.rust.sig.label(),
            row.rust.pass.label(),
            row.rust.err.label(),
            row.js.sig.label(),
            row.js.pass.label(),
            row.js.err.label(),
        )
        .ok();
    }
    writeln!(
        s,
        "\n**Parity:** `{}/{} cells ({:.2}%)` | **Min:** `{:.2}%` | **JS Runtime:** `{}` | **Status:** `{}`",
        report.cells_passed,
        report.cells_total,
        report.parity_pct,
        report.min_pct,
        report.js_runtime,
        report.status
    )
    .ok();
    s
}

fn check_rust_ast_surface(
    root: &Path,
    spec: &ApiSpec,
    rust_sigs: &mut BTreeMap<String, CellStatus>,
    failures: &mut Vec<String>,
) {
    let lib_path = root.join("crates/mudroom-api/src/lib.rs");
    match std::fs::read_to_string(&lib_path) {
        Ok(lib_src) => {
            if !lib_src.contains("#![forbid(unsafe_code)]") {
                failures.push(
                    "Stage A: crates/mudroom-api/src/lib.rs missing `#![forbid(unsafe_code)]`"
                        .to_string(),
                );
            }
        }
        Err(err) => failures.push(format!("Stage A: failed to read lib.rs: {err}")),
    }

    let gen_path = root.join("crates/mudroom-api/src/generated.rs");
    let gen_src = match std::fs::read_to_string(&gen_path) {
        Ok(s) => s,
        Err(err) => {
            failures.push(format!("Stage A: failed to read generated.rs: {err}"));
            for op in &spec.op {
                rust_sigs.insert(op.id.clone(), CellStatus::Fail);
            }
            return;
        }
    };

    let ast = match syn::parse_file(&gen_src) {
        Ok(f) => f,
        Err(err) => {
            failures.push(format!("Stage A syn parse error in generated.rs: {err}"));
            for op in &spec.op {
                rust_sigs.insert(op.id.clone(), CellStatus::Fail);
            }
            return;
        }
    };

    let mut method_variants = BTreeSet::new();
    let mut error_variants = BTreeSet::new();
    let mut dispatcher_methods: BTreeMap<String, usize> = BTreeMap::new();
    let mut client_methods: BTreeMap<String, usize> = BTreeMap::new();

    for item in &ast.items {
        match item {
            Item::Enum(e) if e.ident == "HostApiMethod" => {
                for v in &e.variants {
                    method_variants.insert(v.ident.to_string());
                }
            }
            Item::Enum(e) if e.ident == "HostRpcErrorCode" => {
                for v in &e.variants {
                    error_variants.insert(v.ident.to_string());
                }
            }
            Item::Trait(t) if t.ident == "HostRpcDispatcher" => {
                for ti in &t.items {
                    if let TraitItem::Fn(f) = ti {
                        let non_self = f
                            .sig
                            .inputs
                            .iter()
                            .filter(|arg| !matches!(arg, syn::FnArg::Receiver(_)))
                            .count();
                        dispatcher_methods.insert(f.sig.ident.to_string(), non_self);
                    }
                }
            }
            Item::Impl(imp) => {
                let is_client = match &*imp.self_ty {
                    syn::Type::Path(tp) => tp
                        .path
                        .segments
                        .last()
                        .is_some_and(|seg| seg.ident == "MudHostClient"),
                    _ => false,
                };
                if is_client && imp.trait_.is_none() {
                    for ii in &imp.items {
                        if let ImplItem::Fn(f) = ii
                            && matches!(f.vis, Visibility::Public(_))
                        {
                            let non_self = f
                                .sig
                                .inputs
                                .iter()
                                .filter(|arg| !matches!(arg, syn::FnArg::Receiver(_)))
                                .count();
                            client_methods.insert(f.sig.ident.to_string(), non_self);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Check HostRpcErrorCode 1:1
    let expected_err_variants: BTreeSet<String> = spec
        .error_code
        .iter()
        .map(|ec| pascal_case(&ec.id.to_lowercase()))
        .collect();
    if error_variants != expected_err_variants {
        failures.push(format!(
            "Stage A syn HostRpcErrorCode mismatch: found {:?}, expected {:?}",
            error_variants, expected_err_variants
        ));
    }

    let excluded = spec.excluded_rust_set();
    let expected_rust_ops: BTreeSet<&str> = spec.op.iter().map(|o| o.rust.as_str()).collect();
    let expected_variants: BTreeSet<String> =
        spec.op.iter().map(|o| pascal_case(&o.rust)).collect();

    // Check extra variants or methods not in [[op]] or [[excluded]]
    for extra_v in method_variants.difference(&expected_variants) {
        failures.push(format!(
            "Stage A syn: HostApiMethod::{extra_v} missing from api/api-spec.toml"
        ));
    }
    for extra_d in dispatcher_methods.keys() {
        if !expected_rust_ops.contains(extra_d.as_str()) {
            failures.push(format!(
                "Stage A syn: HostRpcDispatcher::{extra_d} missing from api/api-spec.toml"
            ));
        }
    }
    for extra_c in client_methods.keys() {
        let qualified = format!("MudHostClient::{extra_c}");
        if !expected_rust_ops.contains(extra_c.as_str()) && !excluded.contains(qualified.as_str()) {
            failures.push(format!(
                "Stage A syn: {qualified} missing from [[op]] and [[excluded]] in api/api-spec.toml"
            ));
        }
    }

    for op in &spec.op {
        let variant = pascal_case(&op.rust);
        let mut ok = true;
        if !method_variants.contains(&variant) {
            ok = false;
            failures.push(format!(
                "Stage A syn: HostApiMethod::{variant} missing for `{}`",
                op.id
            ));
        }
        match dispatcher_methods.get(&op.rust) {
            Some(&cnt) if cnt == op.params.len() => {}
            Some(&cnt) => {
                ok = false;
                failures.push(format!(
                    "Stage A syn: HostRpcDispatcher::{} arg count {cnt} != {}",
                    op.rust,
                    op.params.len()
                ));
            }
            None => {
                ok = false;
                failures.push(format!(
                    "Stage A syn: HostRpcDispatcher::{} missing for `{}`",
                    op.rust, op.id
                ));
            }
        }
        match client_methods.get(&op.rust) {
            Some(&cnt) if cnt == op.params.len() => {}
            Some(&cnt) => {
                ok = false;
                failures.push(format!(
                    "Stage A syn: MudHostClient::{} arg count {cnt} != {}",
                    op.rust,
                    op.params.len()
                ));
            }
            None => {
                ok = false;
                failures.push(format!(
                    "Stage A syn: MudHostClient::{} missing for `{}`",
                    op.rust, op.id
                ));
            }
        }
        rust_sigs.insert(
            op.id.clone(),
            if ok { CellStatus::Ok } else { CellStatus::Fail },
        );
    }
}

fn read_surface_file(root: &Path, rel: &str, failures: &mut Vec<String>) -> Option<String> {
    match std::fs::read_to_string(root.join(rel)) {
        Ok(s) => Some(s),
        Err(err) => {
            failures.push(format!(
                "Stage A JS structural check: failed to read `{rel}`: {err}"
            ));
            None
        }
    }
}

fn check_js_structural_surface(
    root: &Path,
    spec: &ApiSpec,
    js_sigs: &mut BTreeMap<String, CellStatus>,
    failures: &mut Vec<String>,
) {
    let mud_js = read_surface_file(root, "sdk/js/mud.js", failures);
    let img_js = read_surface_file(root, "sdk/js/img.js", failures);
    let mud_dts = read_surface_file(root, "sdk/js/mud.d.ts", failures);
    let img_dts = read_surface_file(root, "sdk/js/img.d.ts", failures);

    for op in &spec.op {
        let (js_opt, dts_opt) = if op.js.starts_with("mud.") {
            (mud_js.as_deref(), mud_dts.as_deref())
        } else {
            (img_js.as_deref(), img_dts.as_deref())
        };
        let (Some(js_src), Some(dts_src)) = (js_opt, dts_opt) else {
            js_sigs.insert(op.id.clone(), CellStatus::Fail);
            continue;
        };
        let leaf = op.js.rsplit('.').next().unwrap_or(&op.js);
        let has_export_entry = js_src.contains(&format!("\"{}\":", op.id));
        let has_js_fn = js_src.contains(&format!("function {leaf}("))
            || js_src.contains(&format!("async {leaf}("));
        let has_dts_decl = dts_src.contains(&format!("function {leaf}("))
            || dts_src.contains(&format!("  {leaf}("));
        let ok = has_export_entry && has_js_fn && has_dts_decl;
        if !ok {
            failures.push(format!(
                "Stage A JS structural check failed for `{}` (`{}`)",
                op.id, op.js
            ));
        }
        js_sigs.insert(
            op.id.clone(),
            if ok { CellStatus::Ok } else { CellStatus::Fail },
        );
    }
}

/// Compares two JSON values recursively with exact integer comparison and IEEE-754 float tolerance (`1e-9`).
pub fn json_approx_eq(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            if let (Some(xi), Some(yi)) = (x.as_i64(), y.as_i64()) {
                return xi == yi;
            }
            if let (Some(xu), Some(yu)) = (x.as_u64(), y.as_u64()) {
                return xu == yu;
            }
            match (x.as_f64(), y.as_f64()) {
                (Some(xf), Some(yf)) => (xf - yf).abs() <= 1e-9,
                _ => x == y,
            }
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| json_approx_eq(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .all(|(k, xv)| ym.get(k).is_some_and(|yv| json_approx_eq(xv, yv)))
        }
        _ => false,
    }
}
