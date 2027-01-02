use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
pub(crate) use mudroom_server::config::LoadedConfig;

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct ConfigArgs {
    /// Path to TOML config file (overrides $MUDROOM_CONFIG and auto-discovery).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    /// Skip all config auto-discovery and $MUDROOM_CONFIG; use built-in defaults.
    #[arg(long, global = true, conflicts_with = "config")]
    pub no_config: bool,
}

pub(crate) fn load_cfg(args: &ConfigArgs) -> Result<LoadedConfig> {
    mudroom_server::config::load_config(args.config.as_deref(), args.no_config)
}
