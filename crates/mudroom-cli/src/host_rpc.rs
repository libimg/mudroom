use std::io::{BufRead, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use mudroom_api::generated::CapabilityLevel;
use mudroom_catalog::resolve_library_path;
use mudroom_server::{MudHostDispatcher, handle_json_rpc_bytes};

use crate::config::load_cfg;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum CapabilityArg {
    ReadOnly,
    #[default]
    StageOnly,
    CommitWithUndo,
}

impl From<CapabilityArg> for CapabilityLevel {
    fn from(v: CapabilityArg) -> Self {
        match v {
            CapabilityArg::ReadOnly => Self::ReadOnly,
            CapabilityArg::StageOnly => Self::StageOnly,
            CapabilityArg::CommitWithUndo => Self::CommitWithUndo,
        }
    }
}

#[derive(Args, Clone)]
pub(crate) struct RpcArgs {
    /// Target SQLite Library (.sqlite/.db) (defaults to local SQLite Library).
    #[arg(
        long = "library",
        visible_alias = "lib",
        alias = "catalog",
        value_name = "PATH"
    )]
    pub library: Option<PathBuf>,
    /// Initial session capability grant (default: stage-only).
    #[arg(long, value_enum, default_value = "stage-only")]
    pub capability: CapabilityArg,
}

pub(crate) fn cmd_rpc(args: RpcArgs, _json: bool) -> Result<()> {
    let cfg = load_cfg(&crate::config::ConfigArgs::default())?.config;
    let lib_path = args
        .library
        .or_else(|| Some(resolve_library_path(None, Some(&cfg))));
    let dispatcher = MudHostDispatcher::new(lib_path, cfg, args.capability.into());

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for line_res in stdin.lock().lines() {
        let line = line_res.context("read JSON-RPC request from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = handle_json_rpc_bytes(&dispatcher, trimmed.as_bytes());
        if let Some(resp_val) = resp {
            serde_json::to_writer(&mut out, &resp_val)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}
