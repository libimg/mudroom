#![forbid(unsafe_code)]

mod catalog;
mod config;
mod doctor;
mod ui;

use std::time::{Duration, Instant};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use mudroom_core::*;
use mudroom_transport::bench::{BenchConfig, run_bench};
use mudroom_transport::*;
use serde_json::{json, to_string, to_string_pretty};

use config::{ConfigArgs, load_cfg};

#[derive(Parser)]
#[command(
    name = "mudroom",
    version,
    about = "Media transport over libimg-io (file://, http(s)://, s3://bucket[/prefix], gs://bucket[/prefix], az://account/container[/prefix], sftp://, smb://)"
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    /// Dry-run a transfer and print resolved destination paths.
    Plan(PlanArgs),
    /// Copy files from one source to one or more destinations.
    Copy(Common),
    /// Copy files and remove source only after all destinations commit.
    Move(Common),
    /// Watch a source for stabilized files and transfer them.
    Watch(WatchArgs),
    /// Probe a remote object's header via bounded HTTP Range read.
    PreviewRemote(PreviewArgs),
    /// Inspect an existing SQLite WAL journal (never creates a missing file).
    Status(StatusArgs),
    /// Run deterministic baseline transport benchmarks.
    Bench(BenchArgs),
    /// Validate config, audit env-var bindings, and probe endpoint connectivity read-only.
    Doctor(doctor::DoctorArgs),
    /// Inspect, initialize, convert, merge, verify, search, checkout, and sync photo catalogs across Lightroom, Capture One, darktable, digiKam, Photo Mechanic, Apple Photos, XMP, and Canonical.
    Catalog(catalog::CatalogArgs),
    /// Launch the Mudroom GPU UI (native wgpu desktop window or --web HTTP/SSE PWA server).
    Ui(ui::UiArgs),
}
#[derive(Args)]
struct TuneArgs {
    #[arg(long)]
    preset: Option<ResourcePreset>,
    #[arg(long)]
    threads: Option<usize>,
    #[arg(long, value_parser = parse_bytes)]
    chunk_size: Option<u64>,
    #[arg(long, value_parser = parse_bytes)]
    max_ram: Option<u64>,
    #[arg(long, value_parser = parse_rate_mbps)]
    max_mbps: Option<u64>,
    #[arg(long)]
    max_iops: Option<u64>,
    #[arg(long)]
    fast_copy: Option<FastCopyMode>,
    #[arg(long, value_parser = parse_bytes)]
    stripe_threshold: Option<u64>,
}
impl TuneArgs {
    fn apply(&self, t: &mut TransportConfig) -> Result<()> {
        if let Some(p) = self.preset {
            let keep = (t.header_probe_bytes, t.max_mbps, t.max_iops, t.fast_copy);
            *t = p.config();
            (t.header_probe_bytes, t.max_mbps, t.max_iops, t.fast_copy) = keep;
        }
        t.threads = self.threads.or(t.threads);
        if let Some(cs) = self.chunk_size {
            t.chunk_size = usize::try_from(cs).context("chunk_size overflow")?;
        }
        t.max_ram_bytes = self.max_ram.unwrap_or(t.max_ram_bytes);
        t.max_mbps = self.max_mbps.or(t.max_mbps);
        t.max_iops = self.max_iops.or(t.max_iops);
        t.fast_copy = self.fast_copy.unwrap_or(t.fast_copy);
        t.stripe_threshold_bytes = self.stripe_threshold.unwrap_or(t.stripe_threshold_bytes);
        Ok(())
    }
}
#[derive(Args, Default)]
struct CloudArgs {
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
    fn apply(&self, c: &mut CloudConfig) -> Result<()> {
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
struct NasArgs {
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
    fn apply(&self, n: &mut NasConfig) {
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
#[derive(Args)]
struct Common {
    src: String,
    #[arg(required = true)]
    dests: Vec<String>,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[arg(long)]
    db: Option<PathBuf>,
    #[arg(long)]
    template: Option<String>,
    #[arg(long)]
    ignore: Vec<String>,
    #[arg(long)]
    collision: Option<CollisionPolicy>,
    #[command(flatten)]
    tune: TuneArgs,
    #[arg(long, num_args = 0..=1, default_missing_value = "1", require_equals = true, conflicts_with = "concurrency")]
    sequential: Option<usize>,
    #[arg(long)]
    concurrency: Option<usize>,
    #[arg(long)]
    no_resume: bool,
    #[arg(long, default_value = "put")]
    upload_mode: HttpUploadMode,
    #[arg(long)]
    webdav_mkcol: bool,
    #[arg(long)]
    bearer_token_env: Option<String>,
    #[arg(long)]
    source_bearer_token_env: Option<String>,
    #[arg(long)]
    dest_bearer_token_env: Option<String>,
    #[command(flatten)]
    nas: NasArgs,
    #[arg(long)]
    source_sftp_password_env: Option<String>,
    #[arg(long)]
    dest_sftp_password_env: Option<String>,
    #[arg(long)]
    source_smb_password_env: Option<String>,
    #[arg(long)]
    dest_smb_password_env: Option<String>,
    #[command(flatten)]
    cloud: CloudArgs,
}
#[derive(Args)]
struct PlanArgs {
    #[arg(long)]
    r#move: bool,
    #[arg(long)]
    probe_headers: bool,
    #[command(flatten)]
    c: Common,
}
#[derive(Args)]
struct WatchArgs {
    #[arg(long)]
    r#move: bool,
    #[arg(long)]
    quiescence_ms: Option<u64>,
    #[arg(long)]
    poll_interval_ms: Option<u64>,
    #[arg(long)]
    no_initial: bool,
    #[arg(long)]
    max_events: Option<usize>,
    #[arg(long)]
    timeout_ms: Option<u64>,
    #[command(flatten)]
    c: Common,
}
#[derive(Args)]
struct PreviewArgs {
    url: String,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[arg(long, default_value_t = 256 * 1024)]
    probe_bytes: usize,
    #[arg(long)]
    buffer_fallback_bytes: Option<u64>,
    #[arg(long)]
    bearer_token_env: Option<String>,
    #[command(flatten)]
    nas: NasArgs,
    #[command(flatten)]
    cloud: CloudArgs,
}
#[derive(Args)]
struct StatusArgs {
    #[arg(long)]
    db: PathBuf,
    #[arg(long)]
    status: Option<TransferStatus>,
    #[arg(long)]
    retryable_only: bool,
    #[arg(long, default_value_t = 50)]
    limit: usize,
}
#[derive(Args)]
struct BenchArgs {
    #[arg(long)]
    work_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 3)]
    iterations: usize,
    #[arg(long)]
    quick: bool,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[command(flatten)]
    tune: TuneArgs,
}

struct Session {
    cfg: MudroomConfig,
    src: EndpointUri,
    dests: Vec<EndpointUri>,
    src_http: HttpConfig,
    dst_http: HttpConfig,
    src_nas: NasConfig,
    dst_nas: NasConfig,
    store: Option<SeenStore>,
    eng: TransportEngine,
    tx: Arc<PathTransform>,
}
impl Session {
    fn open(c: &Common, create_db: bool) -> Result<Self> {
        let mut cfg = load_cfg(&c.cfg)?.config;
        if let Some(t) = &c.template {
            cfg.transform.template.clone_from(t);
        }
        cfg.transform.ignore.extend(c.ignore.iter().cloned());
        cfg.transform.collision = c.collision.unwrap_or(cfg.transform.collision);
        c.tune.apply(&mut cfg.transport)?;
        c.nas.apply(&mut cfg.nas);
        c.cloud.apply(&mut cfg.cloud)?;
        let sc = c.sequential.map(|n| n.clamp(1, 2)).or(c.concurrency);
        cfg.transport.source_concurrency = sc.or(cfg.transport.source_concurrency);
        cfg.validate()?;
        let src = parse_uri(&c.src)?;
        let dests: Vec<_> = c
            .dests
            .iter()
            .map(|d| parse_uri(d))
            .collect::<Result<_>>()?;
        check_azure_accounts(&cfg.cloud.azure, &src, &dests)?;
        let (src_http, dst_http) = http_cfgs(c, &src, &dests)?;
        let (src_nas, dst_nas) = nas_cfgs(c, &cfg.nas, &src, &dests)?;
        let store = match &c.db {
            Some(p) if create_db || p.exists() => Some(SeenStore::open(p)?),
            _ => None,
        };
        let eng = TransportEngine::new(cfg.transport.clone(), store.clone())?;
        let tx = Arc::new(PathTransform::compile(cfg.transform.clone())?);
        Ok(Self {
            cfg,
            src,
            dests,
            src_http,
            dst_http,
            src_nas,
            dst_nas,
            store,
            eng,
            tx,
        })
    }
    fn open_src(&self) -> Result<Arc<dyn SourceEndpoint>> {
        Ok(open_source_with(
            &self.src,
            &self.src_http,
            &self.cfg.cloud,
            &self.src_nas,
        )?)
    }
    fn open_dests(&self) -> Result<Vec<Arc<dyn DestEndpoint>>> {
        let open = |u: &EndpointUri| {
            Ok(open_dest_with(
                u,
                &self.dst_http,
                &self.cfg.cloud,
                &self.dst_nas,
            )?)
        };
        self.dests.iter().map(open).collect()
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
        .unwrap_or(mudroom_transport::cloud::azure::AZURE_OAUTH_DEFAULTS.refresh_token_env);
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
fn http_cfgs(c: &Common, s: &EndpointUri, ds: &[EndpointUri]) -> Result<(HttpConfig, HttpConfig)> {
    let d_orig: BTreeSet<_> = ds.iter().filter_map(EndpointUri::http_origin).collect();
    if c.bearer_token_env.is_some() {
        let mut all = d_orig.clone();
        all.extend(s.http_origin());
        if all.len() > 1 {
            bail!("refusing --bearer-token-env across distinct HTTP origins");
        }
    }
    if c.dest_bearer_token_env.is_some() && d_orig.len() > 1 {
        bail!("refusing --dest-bearer-token-env across distinct HTTP destination origins");
    }
    let mk = |tok: &Option<String>| HttpConfig {
        upload_mode: c.upload_mode,
        webdav_mkcol: c.webdav_mkcol,
        bearer_token_env: tok.clone().or_else(|| c.bearer_token_env.clone()),
        ..Default::default()
    };
    Ok((mk(&c.source_bearer_token_env), mk(&c.dest_bearer_token_env)))
}
fn split_nas_pw(
    (scheme, label, flag): (EndpointScheme, &str, &str),
    (shared, src_ov, dst_ov): (&Option<String>, &Option<String>, &Option<String>),
    s: &EndpointUri,
    ds: &[EndpointUri],
) -> Result<(Option<String>, Option<String>)> {
    let orig = |u: &EndpointUri| u.nas_origin().filter(|o| o.0 == scheme);
    let d_orig: BTreeSet<_> = ds.iter().filter_map(orig).collect();
    if shared.is_some() {
        let mut all = BTreeSet::new();
        if src_ov.is_none() {
            all.extend(orig(s));
        }
        if dst_ov.is_none() {
            all.extend(d_orig.iter().cloned());
        }
        if all.len() > 1 {
            bail!("refusing --{flag} across distinct {label} origins");
        }
    }
    if dst_ov.is_some() && d_orig.len() > 1 {
        bail!("refusing --dest-{flag} across distinct {label} destination origins");
    }
    Ok((
        src_ov.clone().or_else(|| shared.clone()),
        dst_ov.clone().or_else(|| shared.clone()),
    ))
}
fn nas_cfgs(
    c: &Common,
    base: &NasConfig,
    s: &EndpointUri,
    ds: &[EndpointUri],
) -> Result<(NasConfig, NasConfig)> {
    let (mut src_n, mut dst_n) = (base.clone(), base.clone());
    (src_n.sftp.password_env, dst_n.sftp.password_env) = split_nas_pw(
        (EndpointScheme::Sftp, "SFTP", "sftp-password-env"),
        (
            &base.sftp.password_env,
            &c.source_sftp_password_env,
            &c.dest_sftp_password_env,
        ),
        s,
        ds,
    )?;
    (src_n.smb.password_env, dst_n.smb.password_env) = split_nas_pw(
        (EndpointScheme::Smb, "SMB", "smb-password-env"),
        (
            &base.smb.password_env,
            &c.source_smb_password_env,
            &c.dest_smb_password_env,
        ),
        s,
        ds,
    )?;
    src_n.validate()?;
    dst_n.validate()?;
    Ok((src_n, dst_n))
}
fn mode_of(mv: bool) -> TransferMode {
    match mv {
        true => TransferMode::Move,
        false => TransferMode::Copy,
    }
}
pub(crate) fn emit(j: bool, v: &impl serde::Serialize, text: impl FnOnce()) -> Result<()> {
    if j {
        println!("{}", to_string_pretty(v)?);
    } else {
        text();
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Plan(a) => cmd_plan(a, cli.json),
        Cmd::Copy(c) => cmd_batch(c, TransferMode::Copy, cli.json),
        Cmd::Move(c) => cmd_batch(c, TransferMode::Move, cli.json),
        Cmd::Watch(a) => cmd_watch(a, cli.json),
        Cmd::PreviewRemote(a) => cmd_preview(a, cli.json),
        Cmd::Status(a) => cmd_status(a, cli.json),
        Cmd::Bench(a) => cmd_bench(a, cli.json),
        Cmd::Doctor(a) => doctor::cmd_doctor(a, cli.json),
        Cmd::Catalog(a) => catalog::cmd_catalog(a, cli.json),
        Cmd::Ui(a) => ui::cmd_ui(a, cli.json),
    }
}
fn cmd_plan(a: PlanArgs, j: bool) -> Result<()> {
    let s = Session::open(&a.c, false)?;
    let src = s.open_src()?;
    let (m, res, ph) = (mode_of(a.r#move), !a.c.no_resume, a.probe_headers);
    let p = s.eng.plan(&*src, &s.dests, &s.tx, m, res, ph)?;
    emit(j, &p, || {
        let (n, sk, b) = (p.items.len(), p.skipped.len(), p.total_known_bytes);
        println!("planned={n} skipped={sk} bytes={b}");
        for it in &p.items {
            let fmt = |d: &PlannedDest| format!("{}/{}", d.endpoint, d.dest_key);
            let ds: Vec<_> = it.destinations.iter().map(fmt).collect();
            println!("  {} -> {}", it.source_entry.key, ds.join(", "));
        }
    })
}
fn cmd_batch(c: Common, mode: TransferMode, j: bool) -> Result<()> {
    let s = Session::open(&c, true)?;
    let r = s.eng.transfer_batch(BatchTransferRequest {
        source: s.open_src()?,
        destinations: s.open_dests()?,
        entries: None,
        transform: s.tx,
        mode,
        resume: !c.no_resume,
    })?;
    emit(j, &r, || {
        let (ok, f) = (r.files_succeeded, r.files_failed);
        let (ig, b) = (r.files_ignored, r.total_bytes_read);
        println!("ok={ok} failed={f} ignored={ig} bytes={b}");
    })?;
    if r.files_failed > 0 {
        bail!("{} file(s) failed", r.files_failed);
    }
    Ok(())
}
fn cmd_watch(a: WatchArgs, j: bool) -> Result<()> {
    let s = Session::open(&a.c, true)?;
    let ds = s.open_dests()?;
    let ws = s.store.clone().map_or_else(SeenStore::open_in_memory, Ok)?;
    let q = a.quiescence_ms.unwrap_or(s.cfg.watch.quiescence_ms);
    let p = a.poll_interval_ms.unwrap_or(s.cfg.watch.poll_interval_ms);
    let wcfg = WatchConfig {
        quiescence: Duration::from_millis(q),
        poll_interval: Duration::from_millis(p),
        emit_initial: !a.no_initial,
        ..Default::default()
    };
    let (src, h): (Arc<dyn SourceEndpoint>, _) = if s.src.scheme() == EndpointScheme::File {
        let fe = Arc::new(FileEndpoint::from_uri(&s.src)?);
        let h = Watcher::start_local(Arc::clone(&fe), wcfg, ws)?;
        (fe, h)
    } else {
        let se = s.open_src()?;
        let h = Watcher::start_remote(Arc::clone(&se), wcfg, ws)?;
        (se, h)
    };
    let end = a
        .timeout_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let (mut n, mut seq, mut failed) = (0usize, s.tx.config().seq_start, false);
    let mode = mode_of(a.r#move);
    while a.max_events.is_none_or(|m| n < m) {
        while let Ok(e) = h.errors().try_recv() {
            eprintln!("watch error: {e}");
        }
        let rem = end.map(|d| d.saturating_duration_since(Instant::now()));
        if rem.is_some_and(|d| d.is_zero()) {
            break;
        }
        let wait = rem.unwrap_or(Duration::MAX).min(Duration::from_millis(100));
        let ev = match h.events().recv_timeout(wait) {
            Ok(ev) => ev,
            Err(e) if e.is_disconnected() => break,
            Err(_) => continue,
        };
        if ev.kind == WatchEventKind::Removed {
            h.mark_removed(&ev.entry.key)?;
            continue;
        }
        let req = TransferRequest {
            source: Arc::clone(&src),
            destinations: ds.clone(),
            entry: ev.entry.clone(),
            transform: Arc::clone(&s.tx),
            mode,
            sequence: seq,
            resume: !a.c.no_resume,
        };
        let r = match s.eng.transfer_one(req) {
            Ok(r) => r,
            Err(e) => {
                failed = true;
                eprintln!("watch error ({}): {e}", ev.entry.key);
                continue;
            }
        };
        seq = seq.saturating_add(u64::from(!r.ignored));
        if r.is_ok() {
            h.mark_seen(&ev.entry, r.blake3)?;
        } else {
            failed = true;
        }
        n += 1;
        if j {
            println!("{}", to_string(&r)?);
        } else {
            let (k, ok, b) = (&r.source_key, r.is_ok(), r.bytes_read);
            println!("{k}: ok={ok} bytes={b}");
        }
    }
    h.stop();
    if failed {
        bail!("one or more watched transfers failed");
    }
    Ok(())
}
fn cmd_preview(a: PreviewArgs, j: bool) -> Result<()> {
    let mut cfg = load_cfg(&a.cfg)?.config;
    a.cloud.apply(&mut cfg.cloud)?;
    cfg.cloud.validate()?;
    let (base, key) = EndpointUri::parse(&a.url)?.split_last_segment()?;
    let fb = a.buffer_fallback_bytes.map(RangeFallbackPolicy::BufferFull);
    let hc = HttpConfig {
        range_fallback: fb.unwrap_or_default(),
        bearer_token_env: a.bearer_token_env,
        ..Default::default()
    };
    a.nas.apply(&mut cfg.nas);
    cfg.nas.validate()?;
    let eng = TransportEngine::new(cfg.transport, None)?;
    let src = open_source_with(&base, &hc, &cfg.cloud, &cfg.nas)?;
    let r = eng.preview_remote(src, key, a.probe_bytes)?;
    emit(j, &r, || {
        let (k, sz, pr) = (&r.key, r.size_bytes, r.probe_bytes_read);
        let (rq, h) = (r.range_requests, &r.header_blake3_8);
        println!("{k} size={sz:?} probed={pr} reqs={rq} blake3_8={h}");
    })
}
fn cmd_status(a: StatusArgs, j: bool) -> Result<()> {
    if !a.db.exists() {
        bail!("journal does not exist: {}", a.db.display());
    }
    let st = SeenStore::open(&a.db)?;
    let (mode, s) = (st.journal_mode()?, st.summary()?);
    let rows = st.list_transfers(a.status, a.retryable_only, a.limit)?;
    let out = json!({ "db": a.db, "journal_mode": mode, "summary": s, "transfers": rows });
    emit(j, &out, || {
        let (db, sn, c) = (a.db.display(), s.seen_entries, s.committed);
        let (sk, f, rf) = (s.skipped, s.failed, s.retryable_failed);
        println!(
            "db={db} mode={mode} seen={sn} committed={c} skipped={sk} failed={f} (retry={rf})"
        );
    })
}
fn cmd_bench(a: BenchArgs, j: bool) -> Result<()> {
    let mut transport = load_cfg(&a.cfg)?.config.transport;
    a.tune.apply(&mut transport)?;
    transport.validate()?;
    let r = run_bench(&BenchConfig {
        work_dir: a.work_dir,
        iterations: a.iterations,
        quick: a.quick,
        transport,
    })?;
    emit(j, &r, || {
        let (pr, th, cs, rm, it) = (
            r.preset,
            r.threads,
            r.chunk_size,
            r.max_ram_bytes,
            r.iterations,
        );
        println!("preset={pr:?} threads={th} chunk={cs} max_ram={rm} iters={it}");
        for b in &r.cases {
            let (nm, f, by) = (&b.name, b.files, b.bytes);
            let (ms, mb, fps) = (b.median_ms, b.mb_per_s, b.files_per_s);
            let (ru, fc, st) = (b.stats.slab_reuses, b.fast_copy_hits, b.stats.striped_reads);
            let err = match (b.target_mbps, b.throttle_err_pct) {
                (Some(t), Some(e)) => format!(" target={t} ({e:+.1}%)"),
                _ => String::new(),
            };
            println!(
                "  {nm:<16} {f:>5}f {by:>10}B {ms:>7.2}ms {mb:>7.1} MB/s {fps:>7.0} f/s reuse={ru} fc={fc} stripe={st}{err}"
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_preserves_non_preset_toml_transport_fields() {
        let cfg = MudroomConfig::from_toml_str(
            r#"
            [transport]
            header_probe_bytes = "512KiB"
            max_mbps = "20MB/s"
            max_iops = 123
            fast_copy = "never"
            "#,
        )
        .unwrap();
        let mut t = cfg.transport.clone();
        let args = TuneArgs {
            preset: Some(ResourcePreset::Quiet),
            threads: None,
            chunk_size: None,
            max_ram: None,
            max_mbps: None,
            max_iops: None,
            fast_copy: None,
            stripe_threshold: None,
        };
        args.apply(&mut t).unwrap();
        assert_eq!(t.preset, ResourcePreset::Quiet);
        assert_eq!(t.threads, Some(2));
        assert_eq!(t.chunk_size, 256 << 10);
        assert_eq!(t.max_ram_bytes, 32 << 20);
        assert_eq!(t.stripe_threshold_bytes, 64 << 20);
        assert_eq!(t.header_probe_bytes, 512 << 10);
        assert_eq!(t.max_mbps, Some(20));
        assert_eq!(t.max_iops, Some(123));
        assert_eq!(t.fast_copy, FastCopyMode::Never);

        // Explicit CLI flags still override preserved TOML values.
        let mut t2 = cfg.transport;
        let args2 = TuneArgs {
            preset: Some(ResourcePreset::Ludicrous),
            max_mbps: Some(50),
            max_iops: Some(999),
            fast_copy: Some(FastCopyMode::Always),
            ..args
        };
        args2.apply(&mut t2).unwrap();
        assert_eq!(t2.header_probe_bytes, 512 << 10);
        assert_eq!(t2.max_mbps, Some(50));
        assert_eq!(t2.max_iops, Some(999));
        assert_eq!(t2.fast_copy, FastCopyMode::Always);
    }
}
