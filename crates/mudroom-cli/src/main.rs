#![forbid(unsafe_code)]

mod agent;
mod config;
mod doctor;
mod edit;
mod host_rpc;
mod io;
mod library;
mod proposal;
mod style;
mod ui;
mod ui_api;
mod upgrade;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, error::ErrorKind};
use mudroom_core::*;
use mudroom_io::*;

const ROOT_EXAMPLES: &str = "\
Examples:
  mud io plan file:///card file:///archive --template \"{yyyy}/{mm}/{stem}.{ext_lower}\"
  mud io copy file:///card file:///nvme file:///backup
  mud lib init
  mud lib query \"rating:>=4 flag:pick\"
  mud edit apply --query \"tag:Wedding\" --ev-rel +0.35 --dry-run
  mud ui --web --open
  mud doctor --json
  mud upgrade --release

Install / update:
  curl -fsSL https://suo.is/mud | sh";

pub(crate) const CLI_VERSION: &str = match option_env!("MUDROOM_RELEASE_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser)]
#[command(
    name = "mud",
    version = CLI_VERSION,
    about = "Fast, local-first photo ingest, library sync, non-destructive edit, and GPU UI over libimg",
    help_template = "{name} {version} - {about}\n\n{usage-heading} {usage}\n\n{all-args}{after-help}",
    after_help = ROOT_EXAMPLES
)]
struct Cli {
    /// Emit structured JSON output.
    #[arg(long, global = true)]
    json: bool,
    /// Emit compact, ANSI-free agent JSON and mud.error@v1 error envelopes (or MUDROOM_AGENT=1).
    #[arg(long, global = true)]
    agent: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Plan, copy, move, watch, probe, inspect status, and benchmark media transport I/O.
    #[command(display_order = 10)]
    Io(Box<io::IoArgs>),
    /// Initialize, check status, manage remotes, sync, import, export, convert, and query Libraries.
    #[command(name = "lib", visible_alias = "library", display_order = 15)]
    Lib(Box<library::LibraryArgs>),
    /// Non-destructive bulk image editing (apply, match-look, apply-style, auto-level, crop, variants, undo-batch, triage).
    #[command(display_order = 20)]
    Edit(Box<edit::EditArgs>),
    /// Inspect, diff, accept, or discard locally staged proposals.
    #[command(display_order = 25)]
    Proposal(Box<proposal::ProposalArgs>),
    /// Run the minimal Foundation Host JSON-RPC 2.0 server over stdio.
    #[command(display_order = 26)]
    Rpc(Box<host_rpc::RpcArgs>),
    /// Run isolated Mudroom JS agent workflows (`burst-cull`, `target-look`, saved or local scripts).
    #[command(display_order = 27)]
    Agent(Box<agent::AgentArgs>),
    /// Launch the Mudroom GPU UI (native wgpu desktop window or --web HTTP/SSE PWA server).
    #[command(display_order = 30)]
    Ui(ui::UiArgs),
    /// Validate config, audit env-var bindings, and probe endpoint connectivity read-only.
    #[command(display_order = 40)]
    Doctor(doctor::DoctorArgs),
    /// Upgrade mud from GitHub Releases or source HEAD, inspect status, or rollback.
    #[command(display_order = 50)]
    Upgrade(upgrade::UpgradeArgs),
}
#[derive(Args, Default)]
pub(crate) struct CloudArgs {
    /// Custom S3-compatible endpoint URL (e.g. MinIO, R2, Ceph).
    #[arg(long)]
    s3_endpoint: Option<String>,
    #[arg(long)]
    s3_region: Option<String>,
    #[arg(long)]
    s3_path_style: Option<bool>,
    #[arg(long)]
    s3_access_key_env: Option<String>,
    #[arg(long)]
    s3_secret_key_env: Option<String>,
    #[arg(long)]
    s3_session_token_env: Option<String>,
    #[arg(long)]
    s3_anonymous: bool,
    /// Custom GCS JSON API endpoint URL.
    #[arg(long)]
    gcs_endpoint: Option<String>,
    #[arg(long)]
    gcs_token_env: Option<String>,
    #[arg(long)]
    gcs_oauth_token_url: Option<String>,
    #[arg(long)]
    gcs_anonymous: bool,
    /// Custom Azure Blob endpoint URL (path-style `{endpoint}/{account}/{container}`).
    #[arg(long)]
    az_endpoint: Option<String>,
    #[arg(long)]
    az_account_env: Option<String>,
    #[arg(long)]
    az_token_env: Option<String>,
    #[arg(long)]
    az_sas_env: Option<String>,
    #[arg(long)]
    az_key_env: Option<String>,
    #[arg(long)]
    az_oauth_token_url: Option<String>,
    #[arg(long)]
    az_anonymous: bool,
    /// Custom Google Drive API v3 base URL (or MUDROOM_GDRIVE_ENDPOINT).
    #[arg(long)]
    gdrive_endpoint: Option<String>,
    #[arg(long)]
    gdrive_token_env: Option<String>,
    #[arg(long)]
    gdrive_oauth_token_url: Option<String>,
    /// Custom Dropbox API v2 base URL (or MUDROOM_DROPBOX_ENDPOINT).
    #[arg(long)]
    dropbox_endpoint: Option<String>,
    /// Custom Dropbox content base URL (or MUDROOM_DROPBOX_CONTENT_ENDPOINT).
    #[arg(long)]
    dropbox_content_endpoint: Option<String>,
    #[arg(long)]
    dropbox_token_env: Option<String>,
    #[arg(long)]
    dropbox_oauth_token_url: Option<String>,
    /// Custom Box Content API v2 endpoint URL (default `https://api.box.com`).
    #[arg(long)]
    box_endpoint: Option<String>,
    /// Custom Box upload base URL (default `https://upload.box.com/api`).
    #[arg(long)]
    box_upload_endpoint: Option<String>,
    #[arg(long)]
    box_token_env: Option<String>,
    #[arg(long)]
    box_oauth_token_url: Option<String>,
    /// Custom Microsoft Graph OneDrive base URL (default `https://graph.microsoft.com/v1.0`).
    #[arg(long)]
    onedrive_endpoint: Option<String>,
    #[arg(long)]
    onedrive_token_env: Option<String>,
    #[arg(long)]
    onedrive_oauth_token_url: Option<String>,
    /// Multipart/resumable/block upload part size (default 8MiB).
    #[arg(long, value_parser = parse_bytes)]
    cloud_part_size: Option<u64>,
}
impl CloudArgs {
    pub(crate) fn apply(&self, c: &mut CloudConfig) -> Result<()> {
        let set = |dst: &mut String, src: &Option<String>| {
            if let Some(v) = src {
                dst.clone_from(v);
            }
        };
        let set_opt = |dst: &mut Option<String>, src: &Option<String>| {
            if src.is_some() {
                dst.clone_from(src);
            }
        };
        set_opt(&mut c.s3.endpoint, &self.s3_endpoint);
        set(&mut c.s3.region, &self.s3_region);
        c.s3.path_style = self.s3_path_style.or(c.s3.path_style);
        set(&mut c.s3.access_key_env, &self.s3_access_key_env);
        set(&mut c.s3.secret_key_env, &self.s3_secret_key_env);
        set(&mut c.s3.session_token_env, &self.s3_session_token_env);
        c.s3.anonymous |= self.s3_anonymous;
        set_opt(&mut c.gcs.endpoint, &self.gcs_endpoint);
        set(&mut c.gcs.token_env, &self.gcs_token_env);
        set_opt(&mut c.gcs.oauth.token_url, &self.gcs_oauth_token_url);
        c.gcs.anonymous |= self.gcs_anonymous;
        set_opt(&mut c.azure.endpoint, &self.az_endpoint);
        set(&mut c.azure.account_env, &self.az_account_env);
        set(&mut c.azure.token_env, &self.az_token_env);
        set(&mut c.azure.sas_env, &self.az_sas_env);
        set(&mut c.azure.account_key_env, &self.az_key_env);
        set_opt(&mut c.azure.oauth.token_url, &self.az_oauth_token_url);
        c.azure.anonymous |= self.az_anonymous;
        set_opt(&mut c.gdrive.endpoint, &self.gdrive_endpoint);
        set(&mut c.gdrive.token_env, &self.gdrive_token_env);
        set_opt(&mut c.gdrive.oauth.token_url, &self.gdrive_oauth_token_url);
        set_opt(&mut c.dropbox.endpoint, &self.dropbox_endpoint);
        set_opt(
            &mut c.dropbox.content_endpoint,
            &self.dropbox_content_endpoint,
        );
        set(&mut c.dropbox.token_env, &self.dropbox_token_env);
        set_opt(
            &mut c.dropbox.oauth.token_url,
            &self.dropbox_oauth_token_url,
        );
        set_opt(&mut c.box_drive.endpoint, &self.box_endpoint);
        set_opt(&mut c.box_drive.upload_endpoint, &self.box_upload_endpoint);
        set(&mut c.box_drive.token_env, &self.box_token_env);
        set_opt(&mut c.box_drive.oauth.token_url, &self.box_oauth_token_url);
        set_opt(&mut c.onedrive.endpoint, &self.onedrive_endpoint);
        set(&mut c.onedrive.token_env, &self.onedrive_token_env);
        set_opt(
            &mut c.onedrive.oauth.token_url,
            &self.onedrive_oauth_token_url,
        );
        if let Some(ps) = self.cloud_part_size {
            c.part_size = usize::try_from(ps).context("cloud_part_size overflow")?;
        }
        Ok(())
    }
}
#[derive(Args)]
pub(crate) struct NasArgs {
    /// SFTP username (overrides [nas.sftp].user when omitted from URI).
    #[arg(long)]
    sftp_user: Option<String>,
    /// Path to SSH private key file for sftp://.
    #[arg(long)]
    sftp_key: Option<PathBuf>,
    /// Env var holding the passphrase for --sftp-key (never a raw secret).
    #[arg(long)]
    sftp_key_passphrase_env: Option<String>,
    /// Env var holding the sftp:// password (never a raw secret).
    #[arg(long)]
    sftp_password_env: Option<String>,
    /// Path to OpenSSH known_hosts file (defaults to ~/.ssh/known_hosts).
    #[arg(long)]
    sftp_known_hosts: Option<PathBuf>,
    /// Disable SSH host-key verification (INSECURE; tests/dev only).
    #[arg(long)]
    sftp_insecure_skip_host_key: bool,
    /// Disable SSH_AUTH_SOCK agent authentication for sftp://.
    #[arg(long)]
    sftp_no_agent: bool,
    /// SMB domain/workgroup (overrides [nas.smb].domain when omitted from URI).
    #[arg(long)]
    smb_domain: Option<String>,
    /// SMB username (overrides [nas.smb].user when omitted from URI).
    #[arg(long)]
    smb_user: Option<String>,
    /// Env var holding the smb:// password (never a raw secret).
    #[arg(long)]
    smb_password_env: Option<String>,
    /// Require SMB3 transport encryption.
    #[arg(long)]
    smb_require_encryption: bool,
}
impl NasArgs {
    pub(crate) fn apply(&self, n: &mut NasConfig) {
        n.sftp.user = self.sftp_user.clone().or_else(|| n.sftp.user.take());
        n.sftp.key_path = self.sftp_key.clone().or_else(|| n.sftp.key_path.take());
        n.sftp.key_passphrase_env = self
            .sftp_key_passphrase_env
            .clone()
            .or_else(|| n.sftp.key_passphrase_env.take());
        n.sftp.password_env = self
            .sftp_password_env
            .clone()
            .or_else(|| n.sftp.password_env.take());
        n.sftp.known_hosts_path = self
            .sftp_known_hosts
            .clone()
            .or_else(|| n.sftp.known_hosts_path.take());
        n.sftp.insecure_skip_host_key |= self.sftp_insecure_skip_host_key;
        if self.sftp_no_agent {
            n.sftp.use_agent = false;
        }
        n.smb.domain = self.smb_domain.clone().or_else(|| n.smb.domain.take());
        n.smb.user = self.smb_user.clone().or_else(|| n.smb.user.take());
        n.smb.password_env = self
            .smb_password_env
            .clone()
            .or_else(|| n.smb.password_env.take());
        n.smb.require_encryption |= self.smb_require_encryption;
    }
}

pub(crate) fn check_azure_accounts(
    az: &AzureConfig,
    s: &EndpointUri,
    ds: &[EndpointUri],
) -> Result<()> {
    if az.anonymous {
        return Ok(());
    }
    let accts: BTreeSet<_> = std::iter::once(s)
        .chain(ds)
        .filter(|u| u.scheme() == EndpointScheme::Az)
        .filter_map(|u| u.cloud_location().ok()?.account)
        .collect();
    if accts.len() <= 1 {
        return Ok(());
    }
    let has = |k: &str| std::env::var(k).is_ok_and(|v| !v.trim().is_empty());
    let rt = az
        .oauth
        .refresh_token_env
        .as_deref()
        .unwrap_or(mudroom_io::cloud::azure::AZURE_OAUTH_DEFAULTS.refresh_token_env);
    if !has(&az.token_env) && !has(rt) {
        bail!("refusing shared Azure SAS/SharedKey credentials across distinct Azure accounts");
    }
    Ok(())
}

pub(crate) fn parse_uri(raw: &str) -> Result<EndpointUri> {
    if raw.contains("://") {
        return Ok(EndpointUri::parse(raw)?);
    }
    Ok(SourceEndpoint::uri(&FileEndpoint::from_path(raw)?).clone())
}

pub(crate) fn emit(j: bool, v: &impl serde::Serialize, text: impl FnOnce()) -> Result<()> {
    if j || style::is_agent() {
        style::print_json(v).map_err(|e| anyhow::anyhow!("{e}"))?;
    } else {
        text();
    }
    Ok(())
}

fn main() -> ExitCode {
    style::init_from_env_args();
    let help_theme = style::Theme::stdout();
    let cmd = Cli::command()
        .styles(style::clap_styles())
        .color(help_theme.color_choice());

    let matches = match cmd.try_get_matches() {
        Ok(m) => m,
        Err(err) => match err.kind() {
            ErrorKind::DisplayHelp => {
                let rendered = if help_theme.is_human() {
                    err.render().ansi().to_string()
                } else {
                    err.render().to_string()
                };
                let plain = style::strip_ansi(&rendered);
                let is_root = plain.lines().any(|l| l.starts_with("Usage: mud ["));
                print!("{}", style::decorate_help(&rendered, help_theme, is_root));
                return ExitCode::SUCCESS;
            }
            ErrorKind::DisplayVersion => {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            _ => {
                style::emit_clap_error(&err);
                return ExitCode::from(u8::try_from(err.exit_code().clamp(1, 255)).unwrap_or(2));
            }
        },
    };

    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(err) => {
            style::emit_clap_error(&err);
            return ExitCode::from(u8::try_from(err.exit_code().clamp(1, 255)).unwrap_or(2));
        }
    };

    if cli.agent || style::env_agent_enabled() {
        style::set_agent_mode(true);
    }
    if cli.json {
        style::set_json_mode(true);
    }
    let json = cli.json || style::is_agent();

    let res = match cli.cmd {
        Cmd::Io(a) => io::cmd_io(*a, json),
        Cmd::Lib(a) => library::cmd_library(*a, json),
        Cmd::Edit(a) => edit::cmd_edit(*a, json),
        Cmd::Proposal(a) => proposal::cmd_proposal(*a, json),
        Cmd::Rpc(a) => host_rpc::cmd_rpc(*a, json),
        Cmd::Agent(a) => agent::cmd_agent(*a, json),
        Cmd::Ui(a) => ui::cmd_ui(a, json),
        Cmd::Doctor(a) => doctor::cmd_doctor(a, json),
        Cmd::Upgrade(a) => upgrade::cmd_upgrade(a, json),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            style::emit_error(&format!("{err:#}"), 1);
            ExitCode::FAILURE
        }
    }
}
