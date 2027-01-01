#![forbid(unsafe_code)]
//! Deterministic Rust/JS SDK code generator for `api/api-spec.toml`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use mudroom_api::codegen::{check_artifacts, write_artifacts};
use mudroom_api::spec::ApiSpec;

#[derive(Debug, Parser)]
#[command(name = "mudroom-api-codegen")]
#[command(about = "Generate or verify Rust and JS SDKs from api/api-spec.toml")]
struct Args {
    /// Repository root directory (defaults to current working directory).
    #[arg(long, default_value = ".")]
    root: PathBuf,

    /// Path to api-spec.toml relative to --root (or absolute).
    #[arg(long, default_value = "api/api-spec.toml")]
    spec: PathBuf,

    /// Fail non-zero if any generated file is missing or out of sync.
    #[arg(long)]
    check: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let spec_path = if args.spec.is_absolute() {
        args.spec.clone()
    } else {
        args.root.join(&args.spec)
    };

    let spec = match ApiSpec::from_file(&spec_path) {
        Ok(spec) => spec,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };

    if args.check {
        match check_artifacts(&spec, &args.root) {
            Ok(()) => {
                println!(
                    "codegen --check passed ({} ops, {} error codes)",
                    spec.op.len(),
                    spec.error_code.len()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(1)
            }
        }
    } else {
        match write_artifacts(&spec, &args.root) {
            Ok(written) => {
                println!(
                    "generated {} file(s) from {}",
                    written.len(),
                    spec_path.display()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::from(1)
            }
        }
    }
}
