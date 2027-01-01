#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mudroom_api::codegen::{CodegenError, check_artifacts, write_artifacts};
use mudroom_api::generated::{
    AssetId, CapabilityLevel, ConflictPolicy, ConnectOptions, EditDelta, HostApiMethod,
    HostRpcErrorCode, ImageHandle, MudHostClient,
};
use mudroom_api::mock::InProcessTransport;
use mudroom_api::parity::{
    ParityOptions, format_matrix_markdown, json_approx_eq, run_parity_check,
};
use mudroom_api::spec::{ApiSpec, SpecError};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("mkdir");
    for entry in std::fs::read_dir(src).expect("readdir") {
        let entry = entry.expect("entry");
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_recursive(&p, &target);
        } else {
            std::fs::copy(&p, &target).expect("copy");
        }
    }
}

#[test]
fn api_spec_validates_canonical_repo_spec() {
    let spec = ApiSpec::from_file(&repo_root().join("api/api-spec.toml")).expect("valid spec");
    assert_eq!(spec.schema_version, 1);
    assert_eq!(spec.op.len(), 24);
    assert_eq!(spec.error_code.len(), 6);
    assert!(spec.op.iter().all(|op| op.bindings == ["host_rpc"]));
    assert!(!spec.op.iter().any(|op| op.id.starts_with("ask.")));
}

#[test]
fn api_spec_rejects_invalid_variants_and_references() {
    let bad_schema = "schema_version = 99\n";
    assert!(matches!(
        ApiSpec::parse_str(bad_schema),
        Err(SpecError::Validation(_))
    ));

    let bad_err_ref = r#"
schema_version = 1
[[error_code]]
id = "INVALID_ARGUMENT"
rust = "HostRpcErrorCode::InvalidArgument"
js = "INVALID_ARGUMENT"
description = "bad"
[[op]]
id = "mud.ping"
module = "session"
stability = "stable"
bindings = ["host_rpc"]
rust = "mud_ping"
js = "mud.ping"
params = []
returns = "bool"
errors = ["NO_SUCH_ERR"]
conformance = ["tests/conformance/x.json"]
"#;
    assert!(matches!(
        ApiSpec::parse_str(bad_err_ref),
        Err(SpecError::Validation(_))
    ));

    let req_after_opt = r#"
schema_version = 1
[[error_code]]
id = "INVALID_ARGUMENT"
rust = "HostRpcErrorCode::InvalidArgument"
js = "INVALID_ARGUMENT"
description = "bad"
[[op]]
id = "mud.ping"
module = "session"
stability = "stable"
bindings = ["host_rpc"]
rust = "mud_ping"
js = "mud.ping"
params = [
  { name = "a", type = "bool", optional = true },
  { name = "b", type = "bool" },
]
returns = "bool"
errors = ["INVALID_ARGUMENT"]
conformance = ["tests/conformance/x.json"]
"#;
    assert!(matches!(
        ApiSpec::parse_str(req_after_opt),
        Err(SpecError::Validation(_))
    ));
}

#[test]
fn codegen_check_passes_cleanly_and_fails_on_drift() {
    let root = repo_root();
    let spec = ApiSpec::from_file(&root.join("api/api-spec.toml")).expect("spec");
    check_artifacts(&spec, &root).expect("repo generated files must match api-spec.toml");

    let tmp = tempfile::Builder::new()
        .prefix("mudroom_api_drift_")
        .tempdir()
        .expect("tempdir");
    write_artifacts(&spec, tmp.path()).expect("write tmp artifacts");
    check_artifacts(&spec, tmp.path()).expect("freshly written artifacts pass check");

    let mud_js = tmp.path().join("sdk/js/mud.js");
    std::fs::write(&mud_js, "// drifted\n").expect("corrupt mud.js");
    let err = check_artifacts(&spec, tmp.path()).expect_err("drift must fail --check");
    assert!(matches!(err, CodegenError::OutOfSync { .. }));
    assert!(err.to_string().contains("sdk/js/mud.js"));
}

#[test]
fn typed_mud_host_client_round_trips_and_handles_errors() {
    let client = MudHostClient::new(InProcessTransport::new());
    let sess = client
        .mud_connect(Some(ConnectOptions {
            library_path: None,
            capability: Some(CapabilityLevel::StageOnly),
        }))
        .expect("connect");
    assert_eq!(sess.protocol_version, 1);
    assert_eq!(sess.capability, CapabilityLevel::StageOnly);

    let proxy = client
        .img_render_proxy(AssetId::from("asset_01"), None)
        .expect("proxy");
    assert_eq!(proxy.as_ref(), "img_asset_01");

    let tel = client
        .img_cull_telemetry(ImageHandle::from("img_asset_01"), None, None)
        .expect("telemetry");
    assert!(tel.sharpness.center_laplacian_var > 0.5);

    let clamped = client
        .img_clamp_safe_headroom(
            EditDelta {
                exposure_ev: Some(4.0),
                contrast: Some(0.25),
                highlights: None,
                shadows: None,
                temperature_k: None,
                tint: None,
                saturation: None,
                params: None,
            },
            None,
        )
        .expect("clamp");
    assert_eq!(clamped.exposure_ev, Some(2.0));

    let mut inputs = BTreeMap::new();
    inputs.insert("in".to_string(), ImageHandle::from("missing_img"));
    let err = client
        .img_run_dag(
            mudroom_api::generated::DagDocument {
                version: "1".to_string(),
                nodes: vec![mudroom_api::generated::DagNode {
                    id: "n1".to_string(),
                    op: "exposure".to_string(),
                    params: serde_json::json!({}),
                }],
            },
            inputs,
            None,
        )
        .expect_err("missing handle must return NOT_FOUND");
    assert_eq!(err.code, HostRpcErrorCode::NotFound);

    let undo_err = client
        .edit_undo_batch("conflict_batch".into(), Some(ConflictPolicy::Abort))
        .expect_err("conflict");
    assert_eq!(undo_err.code, HostRpcErrorCode::Conflict);

    assert_eq!(HostApiMethod::ALL.len(), 24);
    assert_eq!(
        HostApiMethod::from_method_name("img.cull_telemetry"),
        Some(HostApiMethod::ImgCullTelemetry)
    );
}

#[test]
fn syn_bidirectional_surface_check_detects_undocumented_rust_fn() {
    let root = repo_root();
    let tmp = tempfile::Builder::new()
        .prefix("mudroom_api_syn_")
        .tempdir()
        .expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("api")).unwrap();
    std::fs::create_dir_all(tmp.path().join("crates/mudroom-api/src")).unwrap();
    std::fs::create_dir_all(tmp.path().join("sdk/js")).unwrap();
    std::fs::copy(
        root.join("api/api-spec.toml"),
        tmp.path().join("api/api-spec.toml"),
    )
    .unwrap();
    std::fs::copy(
        root.join("crates/mudroom-api/src/lib.rs"),
        tmp.path().join("crates/mudroom-api/src/lib.rs"),
    )
    .unwrap();
    let spec = ApiSpec::from_file(&tmp.path().join("api/api-spec.toml")).unwrap();
    write_artifacts(&spec, tmp.path()).unwrap();
    copy_dir_recursive(
        &root.join("tests/conformance"),
        &tmp.path().join("tests/conformance"),
    );

    // Inject an undocumented `pub fn` into MudHostClient in generated.rs
    let gen_path = tmp.path().join("crates/mudroom-api/src/generated.rs");
    let orig = std::fs::read_to_string(&gen_path).unwrap();
    let injected = orig.replacen(
        "    /// Returns a reference to the underlying `HostTransport`.",
        "    pub fn undocumented_extra(&self) {}\n\n    /// Returns a reference to the underlying `HostTransport`.",
        1,
    );
    std::fs::write(&gen_path, injected).unwrap();

    let report = run_parity_check(
        tmp.path(),
        Path::new("api/api-spec.toml"),
        &ParityOptions {
            run_stage_a: true,
            run_stage_b: false,
            min_pct: 100.0,
            require_chrome: false,
        },
    )
    .unwrap();
    assert_eq!(report.status, "failed");
    assert!(
        report
            .failures
            .iter()
            .any(|f| f.contains("MudHostClient::undocumented_extra"))
    );
}

#[test]
fn parity_gate_achieves_100_percent_and_renders_matrix() {
    let root = repo_root();
    let report = run_parity_check(
        &root,
        Path::new("api/api-spec.toml"),
        &ParityOptions::default(),
    )
    .expect("run parity check");
    assert!(
        report.failures.is_empty(),
        "parity failures: {:?}",
        report.failures
    );
    assert_eq!(report.status, "passed");
    assert_eq!(report.ops_total, 24);
    assert_eq!(report.error_codes_total, 6);
    assert!((report.parity_pct - 100.0).abs() < 1e-9);

    let md = format_matrix_markdown(&report);
    assert!(md.contains("`mud.connect`"));
    assert!(md.contains("`img.cull_telemetry`"));
    assert!(md.contains("`proposals.stage`"));
    assert!(md.contains("`edit.undo_batch`"));
    assert!(md.contains("100.00%"));
}

#[test]
fn json_approx_eq_handles_numeric_int_float_equivalence() {
    let a = serde_json::json!({ "v": 1.0, "arr": [2, 3.0000000001] });
    let b = serde_json::json!({ "v": 1, "arr": [2.0, 3.0] });
    assert!(json_approx_eq(&a, &b));

    let c = serde_json::json!({ "v": 1.5, "arr": [2, 3.0] });
    assert!(!json_approx_eq(&a, &c));

    // Exact integer comparison above 2^53 where f64 loses precision.
    let big_a = serde_json::json!({ "id": (1_i64 << 54) });
    let big_b = serde_json::json!({ "id": (1_i64 << 54) + 1 });
    assert!(!json_approx_eq(&big_a, &big_b));
}

#[test]
fn generated_catalog_domain_types_match_canonical_shapes() {
    use mudroom_api::generated::{BatchId, CullFlag, ProposalStatus, StagedOp, UndoBatchReport};
    assert_eq!(
        serde_json::to_value(CullFlag::None).unwrap(),
        serde_json::json!("none")
    );
    assert_eq!(
        serde_json::to_value(ProposalStatus::Applied).unwrap(),
        serde_json::json!("applied")
    );
    assert_eq!(
        serde_json::to_value(ProposalStatus::Reverted).unwrap(),
        serde_json::json!("reverted")
    );
    let op = StagedOp {
        asset_id: None,
        op_kind: "create_collection".to_string(),
        value: serde_json::json!({ "name": "selects" }),
    };
    assert_eq!(
        serde_json::to_value(&op).unwrap(),
        serde_json::json!({
            "op_kind": "create_collection",
            "value": { "name": "selects" }
        })
    );
    let report = UndoBatchReport {
        reverted_batch_id: BatchId::from("batch_01"),
        undo_batch_id: BatchId::from("batch_undo_01"),
        restored_variants: 2,
        removed_variants: 0,
        restored_fields: 1,
        conflict_count: 0,
        skipped_count: 0,
    };
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        serde_json::json!({
            "reverted_batch_id": "batch_01",
            "undo_batch_id": "batch_undo_01",
            "restored_variants": 2,
            "removed_variants": 0,
            "restored_fields": 1,
            "conflict_count": 0,
            "skipped_count": 0
        })
    );
}
