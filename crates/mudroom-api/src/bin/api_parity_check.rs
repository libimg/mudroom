#![forbid(unsafe_code)]
//! Three-stage Rust<->JS API parity & conformance matrix gate (`api-parity-check`).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use mudroom_api::parity::{ParityOptions, format_matrix_markdown, run_parity_check};

#[derive(Debug, Parser)]
#[command(name = "api-parity-check")]
#[command(
    about = "Verify Rust<->JS Host API parity, conformance fixtures, and 100% coverage matrix"
)]
struct Args {
    /// Repository root directory (defaults to current working directory).
    #[arg(long, default_value = ".")]
    root: PathBuf,

    /// Path to api-spec.toml relative to --root (or absolute).
    #[arg(long, default_value = "api/api-spec.toml")]
    spec: PathBuf,

    /// Print full Stage C parity matrix table.
    #[arg(long)]
    matrix: bool,

    /// Emit JSON report to stdout.
    #[arg(long)]
    json: bool,

    /// Optional path to write the JSON report.
    #[arg(long)]
    out: Option<PathBuf>,

    /// Minimum API parity percentage required to pass (default: 100.0).
    #[arg(long, default_value_t = 100.0)]
    min_pct: f64,

    /// Fail if headless Chrome is unavailable for live V8 JS conformance.
    #[arg(long)]
    require_chrome: bool,

    /// Run Stage A only (codegen --check + syn AST + JS surface).
    #[arg(long)]
    stage_a_only: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let opts = ParityOptions {
        run_stage_a: true,
        run_stage_b: !args.stage_a_only,
        min_pct: args.min_pct,
        require_chrome: args.require_chrome,
    };

    let report = match run_parity_check(&args.root, &args.spec, &opts) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };

    if let Some(out_path) = &args.out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            eprintln!("error creating parent dir {}: {err}", parent.display());
            return ExitCode::from(1);
        }
        match serde_json::to_string_pretty(&report) {
            Ok(json) => {
                if let Err(err) = std::fs::write(out_path, format!("{json}\n")) {
                    eprintln!("error writing {}: {err}", out_path.display());
                    return ExitCode::from(1);
                }
            }
            Err(err) => {
                eprintln!("error serializing report: {err}");
                return ExitCode::from(1);
            }
        }
    }

    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error serializing report: {err}");
                return ExitCode::from(1);
            }
        }
    } else if args.matrix {
        println!("{}", format_matrix_markdown(&report));
    } else {
        println!(
            "api-parity-check: {}/{} cells ({:.2}%, js_runtime={}, status={})",
            report.cells_passed,
            report.cells_total,
            report.parity_pct,
            report.js_runtime,
            report.status
        );
    }

    if report.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        for f in &report.failures {
            eprintln!("  ✗ {f}");
        }
        ExitCode::from(1)
    }
}
