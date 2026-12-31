use std::time::{Duration, Instant};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::library::{LocationIndexQuery, RebindLocationOptions, ScanLocationOptions};
use mudroom_catalog::{
    LibraryIngestObserver, LibraryStore, ReconcileIngestOptions, resolve_library_path,
};
use mudroom_core::*;
use mudroom_io::bench::{BenchConfig, run_bench};
use mudroom_io::*;
use serde_json::{json, to_string};

use crate::config::{ConfigArgs, load_cfg};
use crate::style::{Spinner, Theme};
use crate::{CloudArgs, NasArgs, emit, parse_uri};

const IO_EXAMPLES: &str = "\
Examples:
  mud io plan file:///card file:///archive --template \"{yyyy}/{mm}/{dd}/{stem}.{ext_lower}\"
  mud io copy file:///card file:///nvme file:///backup --db ./mudroom.db
  mud io copy --from file:///card_a --from file:///card_b --to file:///nvme --to file:///backup
  mud io move file:///drop file:///archive --ignore \"*.tmp\"
  mud io watch file:///drop file:///archive --quiescence-ms 500
  mud io locations list
  mud io watcher list
  mud io cache status
  mud io preview-remote https://example.com/photos/frame.jpg --json
  mud io status --db ./mudroom.db
  mud io bench --quick --iterations 3";

#[derive(Args)]
#[command(after_help = IO_EXAMPLES)]
pub(crate) struct IoArgs {
    #[command(subcommand)]
    pub cmd: IoCmd,
}

#[derive(Subcommand)]
pub(crate) enum IoCmd {
    /// Dry-run a transfer and print resolved destination paths.
    Plan(PlanArgs),
    /// Copy files from one or more sources to one or more destinations (`M -> N` deduped).
    #[command(visible_alias = "cp")]
    Copy(Common),
    /// Copy files and remove sources only after all destinations commit (`M -> N` deduped).
    #[command(visible_alias = "mv")]
    Move(Common),
    /// Watch a source for stabilized files and transfer them.
    Watch(WatchArgs),
    /// Manage persisted storage Locations and offline path/file index.
    Locations(LocationsArgs),
    /// Manage persisted Watcher rules (`OnMount` / `Continuous`).
    #[command(visible_alias = "watchers")]
    Watcher(PersistedWatcherArgs),
    /// Inspect, prune, or flush the read-through media cache and WAL upload queue.
    Cache(CacheArgs),
    /// Probe a remote object's header via bounded HTTP Range read.
    PreviewRemote(PreviewArgs),
    /// Inspect an existing SQLite WAL journal (never creates a missing file).
    Status(StatusArgs),
    /// Run deterministic baseline I/O benchmarks.
    Bench(BenchArgs),
}

pub(crate) fn cmd_io(a: IoArgs, j: bool) -> Result<()> {
    match a.cmd {
        IoCmd::Plan(p) => cmd_plan(p, j),
        IoCmd::Copy(c) => cmd_batch(c, TransferMode::Copy, j),
        IoCmd::Move(c) => cmd_batch(c, TransferMode::Move, j),
        IoCmd::Watch(w) => cmd_watch(w, j),
        IoCmd::Locations(l) => cmd_locations(l, j),
        IoCmd::Watcher(w) => cmd_persisted_watcher(w, j),
        IoCmd::Cache(c) => cmd_cache(c, j),
        IoCmd::PreviewRemote(p) => cmd_preview(p, j),
        IoCmd::Status(s) => cmd_status(s, j),
        IoCmd::Bench(b) => cmd_bench(b, j),
    }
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

#[derive(Args)]
pub(crate) struct Common {
    /// Explicit source endpoint(s) (`M -> N` ingest; repeatable).
    #[arg(long = "from", value_name = "SRC")]
    from: Vec<String>,
    /// Explicit destination endpoint(s) (`M -> N` ingest; repeatable).
    #[arg(long = "to", value_name = "DST")]
    to: Vec<String>,
    /// Positional `<SRC> <DST>...` (or `<SRC>...` when `--to` is set; `<DST>...` when `--from` is set).
    #[arg(value_name = "ENDPOINT")]
    endpoints: Vec<String>,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[arg(long)]
    db: Option<PathBuf>,
    /// Unified SQLite Library path for `io <-> catalog` ingest reconciliation.
    #[arg(long, value_name = "PATH")]
    library: Option<PathBuf>,
    /// Disable automatic `io <-> catalog` Library reconciliation.
    #[arg(long, conflicts_with = "library")]
    no_library: bool,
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
pub(crate) struct PlanArgs {
    #[arg(long)]
    r#move: bool,
    #[arg(long)]
    probe_headers: bool,
    #[command(flatten)]
    c: Common,
}
#[derive(Args)]
pub(crate) struct WatchArgs {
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
pub(crate) struct PreviewArgs {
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
pub(crate) struct StatusArgs {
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
pub(crate) struct BenchArgs {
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
    srcs: Vec<EndpointUri>,
    dests: Vec<EndpointUri>,
    src_http: HttpConfig,
    dst_http: HttpConfig,
    src_nas: NasConfig,
    dst_nas: NasConfig,
    store: Option<SeenStore>,
    ingest_observer: Option<Arc<LibraryIngestObserver>>,
    eng: TransportEngine,
    tx: Arc<PathTransform>,
}

fn resolve_endpoints(c: &Common) -> Result<(Vec<String>, Vec<String>)> {
    let (srcs, dests) = match (c.from.is_empty(), c.to.is_empty()) {
        (false, false) => {
            if !c.endpoints.is_empty() {
                bail!(
                    "unexpected positional endpoint(s) {:?} when both --from and --to are specified",
                    c.endpoints
                );
            }
            (c.from.clone(), c.to.clone())
        }
        (false, true) => (c.from.clone(), c.endpoints.clone()),
        (true, false) => (c.endpoints.clone(), c.to.clone()),
        (true, true) => {
            let Some((first, rest)) = c.endpoints.split_first() else {
                bail!("need >= 1 source and >= 1 destination");
            };
            (vec![first.clone()], rest.to_vec())
        }
    };
    if srcs.is_empty() {
        bail!("need >= 1 source");
    }
    if dests.is_empty() {
        bail!("need >= 1 destination");
    }
    Ok((srcs, dests))
}

fn check_cross_origin_endpoints(
    cfg: &MudroomConfig,
    srcs: &[EndpointUri],
    ds: &[EndpointUri],
) -> Result<()> {
    let all: Vec<EndpointUri> = srcs.iter().chain(ds).cloned().collect();
    if let Some((first, rest)) = all.split_first() {
        crate::check_azure_accounts(&cfg.cloud.azure, first, rest)?;
    }
    if cfg.nas.sftp.password_env.is_some() {
        let sftp_origins: BTreeSet<_> = all
            .iter()
            .filter_map(|u| u.nas_origin().filter(|o| o.0 == EndpointScheme::Sftp))
            .collect();
        if sftp_origins.len() > 1 {
            bail!("refusing --sftp-password-env across distinct SFTP origins");
        }
    }
    if cfg.nas.smb.password_env.is_some() {
        let smb_origins: BTreeSet<_> = all
            .iter()
            .filter_map(|u| u.nas_origin().filter(|o| o.0 == EndpointScheme::Smb))
            .collect();
        if smb_origins.len() > 1 {
            bail!("refusing --smb-password-env across distinct SMB origins");
        }
    }
    Ok(())
}

impl Session {
    fn open(c: &Common, create_db: bool, attach_library: bool) -> Result<Self> {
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
        let (raw_srcs, raw_dests) = resolve_endpoints(c)?;
        let srcs: Vec<_> = raw_srcs
            .iter()
            .map(|s| parse_uri(s))
            .collect::<Result<_>>()?;
        let dests: Vec<_> = raw_dests
            .iter()
            .map(|d| parse_uri(d))
            .collect::<Result<_>>()?;
        let all_uris: Vec<_> = srcs.iter().chain(&dests).cloned().collect();
        if let Some((first, rest)) = all_uris.split_first() {
            crate::check_azure_accounts(&cfg.cloud.azure, first, rest)?;
        }
        let (src_http, dst_http) = http_cfgs(c, &srcs, &dests)?;
        let (src_nas, dst_nas) = nas_cfgs(c, &cfg.nas, &srcs, &dests)?;

        let library = if attach_library && !c.no_library {
            let resolved = resolve_library_path(c.library.as_deref(), Some(&cfg));
            let has_explicit_library = c.library.is_some()
                || std::env::var_os("MUDROOM_LIBRARY").is_some_and(|v| !v.is_empty())
                || cfg.library.library_path.is_some();
            let auto_create_default =
                c.db.is_none() && std::env::var_os("XDG_DATA_HOME").is_some_and(|v| !v.is_empty());
            if has_explicit_library || auto_create_default || resolved.is_file() {
                Some(LibraryStore::open(&resolved)?)
            } else {
                None
            }
        } else {
            None
        };

        let store = match &c.db {
            Some(p) if create_db || p.exists() => Some(SeenStore::open(p)?),
            _ => library.as_ref().map(|lib| lib.seen_store().clone()),
        };

        let mut eng = TransportEngine::new(cfg.transport.clone(), store.clone())?;
        let ingest_observer = library.as_ref().map(|lib| {
            let obs = lib.ingest_bridge_observer(ReconcileIngestOptions::default());
            eng.set_commit_observer(Some(obs.clone()));
            obs
        });
        let tx = Arc::new(PathTransform::compile(cfg.transform.clone())?);
        Ok(Self {
            cfg,
            srcs,
            dests,
            src_http,
            dst_http,
            src_nas,
            dst_nas,
            store,
            ingest_observer,
            eng,
            tx,
        })
    }
    fn primary_src(&self) -> &EndpointUri {
        &self.srcs[0]
    }
    fn open_src(&self) -> Result<Arc<dyn SourceEndpoint>> {
        self.open_src_uri(self.primary_src())
    }
    fn open_src_uri(&self, uri: &EndpointUri) -> Result<Arc<dyn SourceEndpoint>> {
        Ok(open_source_with(
            uri,
            &self.src_http,
            &self.cfg.cloud,
            &self.src_nas,
        )?)
    }
    fn open_srcs(&self) -> Result<Vec<MultiSourceInput>> {
        self.srcs
            .iter()
            .map(|u| {
                Ok(MultiSourceInput {
                    source: self.open_src_uri(u)?,
                    entries: None,
                })
            })
            .collect()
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

fn http_cfgs(
    c: &Common,
    ss: &[EndpointUri],
    ds: &[EndpointUri],
) -> Result<(HttpConfig, HttpConfig)> {
    let s_orig: BTreeSet<_> = ss.iter().filter_map(EndpointUri::http_origin).collect();
    let d_orig: BTreeSet<_> = ds.iter().filter_map(EndpointUri::http_origin).collect();
    if c.bearer_token_env.is_some() {
        let mut all = BTreeSet::new();
        if c.source_bearer_token_env.is_none() {
            all.extend(s_orig.iter().cloned());
        }
        if c.dest_bearer_token_env.is_none() {
            all.extend(d_orig.iter().cloned());
        }
        if all.len() > 1 {
            bail!("refusing --bearer-token-env across distinct HTTP origins");
        }
    }
    if c.source_bearer_token_env.is_some() && s_orig.len() > 1 {
        bail!("refusing --source-bearer-token-env across distinct HTTP source origins");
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
    ss: &[EndpointUri],
    ds: &[EndpointUri],
) -> Result<(Option<String>, Option<String>)> {
    let orig = |u: &EndpointUri| u.nas_origin().filter(|o| o.0 == scheme);
    let s_orig: BTreeSet<_> = ss.iter().filter_map(orig).collect();
    let d_orig: BTreeSet<_> = ds.iter().filter_map(orig).collect();
    if shared.is_some() {
        let mut all = BTreeSet::new();
        if src_ov.is_none() {
            all.extend(s_orig.iter().cloned());
        }
        if dst_ov.is_none() {
            all.extend(d_orig.iter().cloned());
        }
        if all.len() > 1 {
            bail!("refusing --{flag} across distinct {label} origins");
        }
    }
    if src_ov.is_some() && s_orig.len() > 1 {
        bail!("refusing --source-{flag} across distinct {label} source origins");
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
    ss: &[EndpointUri],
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
        ss,
        ds,
    )?;
    (src_n.smb.password_env, dst_n.smb.password_env) = split_nas_pw(
        (EndpointScheme::Smb, "SMB", "smb-password-env"),
        (
            &base.smb.password_env,
            &c.source_smb_password_env,
            &c.dest_smb_password_env,
        ),
        ss,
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

fn cmd_plan(a: PlanArgs, j: bool) -> Result<()> {
    let sp = Spinner::start_if(!j, "Planning transfer...");
    let s = Session::open(&a.c, false, false)?;
    let (m, res, ph) = (mode_of(a.r#move), !a.c.no_resume, a.probe_headers);
    if s.srcs.len() == 1 {
        let src = s.open_src()?;
        let p = s.eng.plan(&*src, &s.dests, &s.tx, m, res, ph)?;
        sp.finish_clear();
        return emit(j, &p, || {
            let t = Theme::stdout();
            let g = t.glyphs();
            let (n, sk, b) = (p.items.len(), p.skipped.len(), p.total_known_bytes);
            if t.is_human() {
                println!(
                    "{} {} skipped={} bytes={}",
                    t.header("mud io plan", Some(&format!("{n} planned"))),
                    t.ok(&format!("planned={n}")),
                    t.dim(&sk.to_string()),
                    t.accent(&b.to_string()),
                );
                for it in &p.items {
                    let fmt = |d: &PlannedDest| format!("{}/{}", d.endpoint, d.dest_key);
                    let ds: Vec<_> = it.destinations.iter().map(fmt).collect();
                    println!(
                        "  {} {} {}",
                        it.source_entry.key,
                        t.dim(g.arrow),
                        t.accent(&ds.join(", "))
                    );
                }
            } else {
                println!("planned={n} skipped={sk} bytes={b}");
                for it in &p.items {
                    let fmt = |d: &PlannedDest| format!("{}/{}", d.endpoint, d.dest_key);
                    let ds: Vec<_> = it.destinations.iter().map(fmt).collect();
                    println!("  {} -> {}", it.source_entry.key, ds.join(", "));
                }
            }
        });
    }
    let srcs = s.open_srcs()?;
    let p = s
        .eng
        .plan_multi_source(&srcs, &s.dests, &s.tx, m, res, ph)?;
    sp.finish_clear();
    emit(j, &p, || {
        let (n, sk, b) = (p.items.len(), p.skipped.len(), p.total_known_bytes);
        println!(
            "sources={} planned={n} skipped={sk} bytes={b}",
            p.sources.len()
        );
        for it in &p.items {
            let fmt = |d: &PlannedDest| format!("{}/{}", d.endpoint, d.dest_key);
            let ds: Vec<_> = it.destinations.iter().map(fmt).collect();
            let dup = it
                .deduplicated_from
                .as_ref()
                .map(|(u, k)| format!(" [dedup={u}/{k}]"))
                .unwrap_or_default();
            println!(
                "  {}/{} -> {}{dup}",
                it.source_uri,
                it.source_entry.key,
                ds.join(", ")
            );
        }
    })
}
fn cmd_batch(c: Common, mode: TransferMode, j: bool) -> Result<()> {
    let label = match mode {
        TransferMode::Copy => "Copying media...",
        TransferMode::Move => "Moving media...",
    };
    let sp = Spinner::start_if(!j, label);
    let s = Session::open(&c, true, true)?;
    if s.srcs.len() == 1 {
        let r = s.eng.transfer_batch(BatchTransferRequest {
            source: s.open_src()?,
            destinations: s.open_dests()?,
            entries: None,
            transform: s.tx,
            mode,
            resume: !c.no_resume,
        })?;
        sp.finish_clear();
        if let Some(ref obs) = s.ingest_observer {
            let errs = obs.errors();
            if !errs.is_empty() {
                bail!("library ingest reconciliation error: {}", errs.join("; "));
            }
        }
        emit(j, &r, || {
            let t = Theme::stdout();
            let (ok, f) = (r.files_succeeded, r.files_failed);
            let (ig, b) = (r.files_ignored, r.total_bytes_read);
            if t.is_human() {
                let (mark, status) = if f == 0 {
                    (t.ok(t.glyphs().ok), t.ok(&format!("ok={ok}")))
                } else {
                    (t.err(t.glyphs().err), t.err(&format!("ok={ok} failed={f}")))
                };
                println!(
                    "{mark} {status} ignored={} bytes={}",
                    t.dim(&ig.to_string()),
                    t.accent(&b.to_string()),
                );
            } else {
                println!("ok={ok} failed={f} ignored={ig} bytes={b}");
            }
        })?;
        if r.files_failed > 0 {
            bail!("{} file(s) failed", r.files_failed);
        }
        return Ok(());
    }
    let r = s.eng.transfer_multi_source(MultiSourceTransferRequest {
        sources: s.open_srcs()?,
        destinations: s.open_dests()?,
        transform: s.tx,
        mode,
        resume: !c.no_resume,
    })?;
    sp.finish_clear();
    if let Some(ref obs) = s.ingest_observer {
        let errs = obs.errors();
        if !errs.is_empty() {
            bail!("library ingest reconciliation error: {}", errs.join("; "));
        }
    }
    emit(j, &r, || {
        println!(
            "sources={} ok={} unique={} deduped={} failed={} ignored={} bytes={} dest_bytes={}",
            r.sources_scanned,
            r.files_succeeded,
            r.unique_blobs_transferred,
            r.deduped_duplicates,
            r.files_failed,
            r.files_ignored,
            r.total_bytes_read,
            r.total_dest_bytes_written
        );
    })?;
    if r.files_failed > 0 {
        bail!("{} file(s) failed", r.files_failed);
    }
    Ok(())
}
fn cmd_watch(a: WatchArgs, j: bool) -> Result<()> {
    let s = Session::open(&a.c, true, true)?;
    if s.srcs.len() != 1 {
        bail!(
            "`mud io watch` accepts exactly 1 source endpoint (use `mud io watcher` for multi-source persisted watchers)"
        );
    }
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
    let primary_src = s.primary_src().clone();
    let (src, h): (Arc<dyn SourceEndpoint>, _) = if primary_src.scheme() == EndpointScheme::File {
        let fe = Arc::new(FileEndpoint::from_uri(&primary_src)?);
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
    if let Some(ref obs) = s.ingest_observer {
        let errs = obs.errors();
        if !errs.is_empty() {
            bail!("library ingest reconciliation error: {}", errs.join("; "));
        }
    }
    if failed {
        bail!("one or more watched transfers failed");
    }
    Ok(())
}
fn cmd_preview(a: PreviewArgs, j: bool) -> Result<()> {
    let sp = Spinner::start_if(!j, "Probing remote header...");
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
    sp.finish_clear();
    emit(j, &r, || {
        let t = Theme::stdout();
        let (k, sz, pr) = (&r.key, r.size_bytes, r.probe_bytes_read);
        let (rq, h) = (r.range_requests, &r.header_blake3_8);
        if t.is_human() {
            println!(
                "{} {} size={sz:?} probed={} reqs={rq} blake3_8={}",
                t.ok(t.glyphs().ok),
                t.bold(k.as_str()),
                t.accent(&pr.to_string()),
                t.dim(h),
            );
        } else {
            println!("{k} size={sz:?} probed={pr} reqs={rq} blake3_8={h}");
        }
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
        let t = Theme::stdout();
        let g = t.glyphs();
        let (db, sn, c) = (a.db.display(), s.seen_entries, s.committed);
        let (sk, f, rf) = (s.skipped, s.failed, s.retryable_failed);
        if t.is_human() {
            println!(
                "{} db={} mode={} seen={sn} committed={} skipped={sk} failed={} (retry={rf})",
                t.header("mud io status", None),
                t.accent(&db.to_string()),
                t.code(&mode),
                t.ok(&c.to_string()),
                if f == 0 {
                    t.dim("0")
                } else {
                    t.err(&f.to_string())
                },
            );
        } else {
            println!(
                "db={db} mode={mode} seen={sn} committed={c} skipped={sk} failed={f} (retry={rf})"
            );
        }
        for row in &rows {
            let status_str = row.outcome.status.as_str();
            let dest = match &row.outcome.dest_key {
                Some(k) => format!(
                    "{}/{}",
                    row.outcome.dest_uri.as_str().trim_end_matches('/'),
                    k
                ),
                None => row.outcome.dest_uri.to_string(),
            };
            let retry_tag = if row.outcome.status == TransferStatus::Failed && row.outcome.retryable
            {
                " retryable"
            } else {
                ""
            };
            let err_suffix = row
                .outcome
                .error
                .as_deref()
                .filter(|e| !e.is_empty())
                .map(|e| format!(" err={e}"))
                .unwrap_or_default();
            if t.is_human() {
                let st_fmt = match row.outcome.status {
                    TransferStatus::Committed => t.ok(status_str),
                    TransferStatus::Skipped => t.dim(status_str),
                    TransferStatus::Failed => t.err(status_str),
                };
                println!(
                    "  [{st_fmt}{retry_tag}] {} {} {} ({}B, attempts={}){err_suffix}",
                    row.source.key,
                    t.dim(g.arrow),
                    t.accent(&dest),
                    row.outcome.bytes_written,
                    row.attempts,
                );
            } else {
                println!(
                    "  [{status_str}{retry_tag}] {} -> {dest} ({}B, attempts={}){err_suffix}",
                    row.source.key, row.outcome.bytes_written, row.attempts,
                );
            }
        }
    })
}
fn cmd_bench(a: BenchArgs, j: bool) -> Result<()> {
    let sp = Spinner::start_if(!j, "Running I/O benchmarks...");
    let mut transport = load_cfg(&a.cfg)?.config.transport;
    a.tune.apply(&mut transport)?;
    transport.validate()?;
    let r = run_bench(&BenchConfig {
        work_dir: a.work_dir,
        iterations: a.iterations,
        quick: a.quick,
        transport,
    })?;
    sp.finish_clear();
    emit(j, &r, || {
        let t = Theme::stdout();
        let (pr, th, cs, rm, it) = (
            r.preset,
            r.threads,
            r.chunk_size,
            r.max_ram_bytes,
            r.iterations,
        );
        if t.is_human() {
            println!(
                "{} preset={} threads={th} chunk={cs} max_ram={rm} iters={it}",
                t.header("mud io bench", None),
                t.code(&format!("{pr:?}")),
            );
        } else {
            println!("preset={pr:?} threads={th} chunk={cs} max_ram={rm} iters={it}");
        }
        for b in &r.cases {
            let (nm, f, by) = (&b.name, b.files, b.bytes);
            let (ms, mb, fps) = (b.median_ms, b.mb_per_s, b.files_per_s);
            let (ru, fc, st) = (b.stats.slab_reuses, b.fast_copy_hits, b.stats.striped_reads);
            let err = match (b.target_mbps, b.throttle_err_pct) {
                (Some(t), Some(e)) => format!(" target={t} ({e:+.1}%)"),
                _ => String::new(),
            };
            if t.is_human() {
                println!(
                    "  {} {f:>5}f {by:>10}B {:>7.2}ms {} {:>7.0} f/s reuse={ru} fc={fc} stripe={st}{err}",
                    t.accent(&format!("{nm:<16}")),
                    ms,
                    t.ok(&format!("{mb:>7.1} MB/s")),
                    fps,
                );
            } else {
                println!(
                    "  {nm:<16} {f:>5}f {by:>10}B {ms:>7.2}ms {mb:>7.1} MB/s {fps:>7.0} f/s reuse={ru} fc={fc} stripe={st}{err}"
                );
            }
        }
    })
}

#[derive(Args)]
pub(crate) struct LocationsArgs {
    #[arg(long, global = true, value_name = "PATH")]
    library: Option<PathBuf>,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[command(subcommand)]
    cmd: LocationsCmd,
}

#[derive(Subcommand)]
enum LocationsCmd {
    /// List all persisted Locations (online and offline).
    List,
    /// Register or update a named Location.
    Add {
        name: String,
        uri: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        kind: Option<LocationKind>,
        #[arg(long)]
        role: Option<LocationUsageRole>,
        #[arg(long)]
        volume_id: Option<String>,
        #[arg(long)]
        auth_binding: Option<String>,
        #[arg(long)]
        probe: bool,
    },
    /// Probe reachability for a Location without wiping cached offline index rows.
    Probe { id: String },
    /// Scan a Location's directory tree into `location_index`.
    Scan {
        id: String,
        #[arg(long)]
        hash: bool,
        #[arg(long)]
        no_etag: bool,
        #[arg(long)]
        prune_missing: bool,
    },
    /// Browse cached `location_index` paths (works even while Offline).
    Tree {
        id: String,
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Rebind a Location URI prefix and/or OS volume UUID across registry and catalog bindings.
    Rebind {
        from_prefix: String,
        to_prefix: String,
        #[arg(long)]
        volume_id: Option<String>,
        #[arg(long)]
        verify: bool,
    },
    /// Remove a Location registration and its local cached index (never deletes remote media).
    Remove { id: String },
}

#[derive(Args)]
pub(crate) struct PersistedWatcherArgs {
    #[arg(long, global = true, value_name = "PATH")]
    library: Option<PathBuf>,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[command(subcommand)]
    cmd: PersistedWatcherCmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliWatcherTrigger {
    OnMount,
    Continuous,
}
impl From<CliWatcherTrigger> for WatcherTriggerMode {
    fn from(v: CliWatcherTrigger) -> Self {
        match v {
            CliWatcherTrigger::OnMount => Self::OnMount,
            CliWatcherTrigger::Continuous => Self::Continuous,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliIngestFilter {
    QueueHumanFilter,
    Immediate,
}
impl From<CliIngestFilter> for IngestFilterMode {
    fn from(v: CliIngestFilter) -> Self {
        match v {
            CliIngestFilter::QueueHumanFilter => Self::QueueHumanFilter,
            CliIngestFilter::Immediate => Self::Immediate,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliTransferMode {
    Copy,
    Move,
}
impl From<CliTransferMode> for TransferMode {
    fn from(v: CliTransferMode) -> Self {
        match v {
            CliTransferMode::Copy => Self::Copy,
            CliTransferMode::Move => Self::Move,
        }
    }
}

#[derive(Subcommand)]
enum PersistedWatcherCmd {
    /// List persisted Watcher specifications.
    List,
    /// Add or update a persisted Watcher specification.
    Add {
        name: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long = "from", required = true)]
        sources: Vec<String>,
        #[arg(long = "to", required = true)]
        dests: Vec<String>,
        #[arg(long, value_enum, default_value = "continuous")]
        trigger: CliWatcherTrigger,
        #[arg(long, value_enum, default_value = "queue-human-filter")]
        filter: CliIngestFilter,
        #[arg(long, value_enum, default_value = "copy")]
        mode: CliTransferMode,
        #[arg(long)]
        template: Option<String>,
        #[arg(long)]
        ignore: Vec<String>,
        #[arg(long, default_value_t = 500)]
        quiescence_ms: u64,
        #[arg(long, default_value_t = 2000)]
        poll_interval_ms: u64,
        #[arg(long)]
        no_initial: bool,
        #[arg(long)]
        disabled: bool,
    },
    /// Enable a persisted Watcher specification.
    Enable { id: String },
    /// Disable a persisted Watcher specification.
    Disable { id: String },
    /// Delete a persisted Watcher specification.
    Remove { id: String },
    /// Execute a single sweep of a persisted Watcher specification.
    RunOnce { id: String },
}

#[derive(Args)]
pub(crate) struct CacheArgs {
    #[arg(long, global = true, value_name = "PATH")]
    library: Option<PathBuf>,
    #[arg(long, global = true, value_name = "DIR")]
    cache_dir: Option<PathBuf>,
    #[arg(long, global = true, value_parser = parse_bytes)]
    max_bytes: Option<u64>,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[command(subcommand)]
    cmd: CacheCmd,
}

#[derive(Subcommand)]
enum CacheCmd {
    /// Show read-through cache budget/usage and pending WAL upload queue items.
    Status,
    /// Evict unpinned LRU cache entries down to budget.
    Prune {
        #[arg(long, value_parser = parse_bytes)]
        target_bytes: Option<u64>,
    },
    /// Drain pending offline WAL uploads to reachable destinations.
    Flush,
}

fn open_cli_library(library: Option<&PathBuf>, cfg: &MudroomConfig) -> Result<LibraryStore> {
    let resolved = resolve_library_path(library.map(PathBuf::as_path), Some(cfg));
    Ok(LibraryStore::open(&resolved)?)
}

fn default_cache_dir(lib: &LibraryStore) -> PathBuf {
    if let Some(p) = lib.path().and_then(|p| p.parent()) {
        return p.join("cache");
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg.trim()).join("mudroom").join("cache");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home.trim())
            .join(".cache")
            .join("mudroom")
            .join("cache");
    }
    PathBuf::from(".mudroom").join("cache")
}

fn cmd_locations(a: LocationsArgs, j: bool) -> Result<()> {
    let cfg = load_cfg(&a.cfg)?.config;
    let lib = open_cli_library(a.library.as_ref(), &cfg)?;
    match a.cmd {
        LocationsCmd::List => {
            let locs = lib.list_locations()?;
            emit(j, &locs, || {
                println!("locations={}", locs.len());
                for l in &locs {
                    println!(
                        "  {} [{}] ({}, {}) {} files={} bytes={}",
                        l.id,
                        l.reachability.label(),
                        l.kind.as_str(),
                        l.role.as_str(),
                        l.redacted_uri,
                        l.indexed_file_count,
                        l.indexed_total_bytes
                    );
                }
            })
        }
        LocationsCmd::Add {
            name,
            uri,
            id,
            kind,
            role,
            volume_id,
            auth_binding,
            probe,
        } => {
            let ep = parse_uri(&uri)?;
            let loc_id = match id {
                Some(raw) => LocationId::parse(&raw)?,
                None => LocationId::from_uri(&ep),
            };
            let existing = lib.get_location(&loc_id)?;
            let rec = LocationRecord {
                id: loc_id.clone(),
                name,
                kind: kind
                    .or_else(|| existing.as_ref().map(|e| e.kind))
                    .unwrap_or_else(|| LocationKind::from_scheme(ep.scheme())),
                redacted_uri: redact_uri_credentials(ep.as_str()),
                volume_identity: volume_id
                    .as_deref()
                    .and_then(normalize_volume_identity)
                    .or_else(|| existing.as_ref().and_then(|e| e.volume_identity.clone())),
                role: role
                    .or_else(|| existing.as_ref().map(|e| e.role))
                    .unwrap_or_default(),
                auth_binding: auth_binding
                    .or_else(|| existing.as_ref().and_then(|e| e.auth_binding.clone())),
                reachability: existing.as_ref().map_or_else(
                    || ReachabilityState::Offline {
                        last_seen_ms: None,
                        reason: "registered; not yet probed".to_owned(),
                    },
                    |e| e.reachability.clone(),
                ),
                last_online_ms: existing.as_ref().and_then(|e| e.last_online_ms),
                indexed_file_count: existing.as_ref().map_or(0, |e| e.indexed_file_count),
                indexed_total_bytes: existing.as_ref().map_or(0, |e| e.indexed_total_bytes),
            };
            lib.upsert_location(&rec)?;
            let final_rec = if probe {
                lib.probe_location_presence(&loc_id, &cfg)?
            } else {
                lib.get_location(&loc_id)?.unwrap_or(rec)
            };
            emit(j, &final_rec, || {
                println!(
                    "added {} ({}) [{}]",
                    final_rec.id,
                    final_rec.redacted_uri,
                    final_rec.reachability.label()
                );
            })
        }
        LocationsCmd::Probe { id } => {
            let loc_id = LocationId::parse(&id)?;
            let rec = lib.probe_location_presence(&loc_id, &cfg)?;
            emit(j, &rec, || {
                println!(
                    "{} [{}] {} (indexed={})",
                    rec.id,
                    rec.reachability.label(),
                    rec.redacted_uri,
                    rec.indexed_file_count
                );
            })
        }
        LocationsCmd::Scan {
            id,
            hash,
            no_etag,
            prune_missing,
        } => {
            let loc_id = LocationId::parse(&id)?;
            let rep = lib.scan_location_index(
                &loc_id,
                &ScanLocationOptions {
                    compute_blake3: hash,
                    use_etag: !no_etag,
                    prune_missing,
                },
                &cfg,
            )?;
            emit(j, &rep, || {
                println!(
                    "{} [{}] scanned={} missing={} total_indexed={}",
                    rep.location_id,
                    rep.reachability.label(),
                    rep.scanned_entries,
                    rep.missing_marked,
                    rep.total_indexed
                );
            })
        }
        LocationsCmd::Tree {
            id,
            prefix,
            search,
            offset,
            limit,
        } => {
            let loc_id = LocationId::parse(&id)?;
            let page = lib.list_location_index(&LocationIndexQuery {
                location_id: loc_id,
                prefix,
                search,
                presence: None,
                include_tombstoned: false,
                offset,
                limit,
            })?;
            emit(j, &page, || {
                println!(
                    "{} total={} offset={} showing={}",
                    page.location_id,
                    page.total,
                    page.offset,
                    page.entries.len()
                );
                for e in &page.entries {
                    println!(
                        "  [{}] {} bytes={:?}",
                        e.presence.as_str(),
                        e.rel_path,
                        e.byte_len
                    );
                }
            })
        }
        LocationsCmd::Rebind {
            from_prefix,
            to_prefix,
            volume_id,
            verify,
        } => {
            let rep = lib.rebind_location_prefix(&RebindLocationOptions {
                from_prefix,
                to_prefix,
                volume_identity: volume_id,
                verify,
            })?;
            emit(j, &rep, || {
                println!(
                    "rebound locations={} assets={} bindings={} ({} -> {})",
                    rep.locations_rebound,
                    rep.assets_rebound,
                    rep.bindings_rebound,
                    rep.normalized_from,
                    rep.normalized_to
                );
            })
        }
        LocationsCmd::Remove { id } => {
            let loc_id = LocationId::parse(&id)?;
            let removed = lib.remove_location(&loc_id)?;
            let out = json!({ "location_id": loc_id, "removed": removed });
            emit(j, &out, || {
                println!("location {loc_id} removed={removed}");
            })
        }
    }
}

fn cmd_persisted_watcher(a: PersistedWatcherArgs, j: bool) -> Result<()> {
    let cfg = load_cfg(&a.cfg)?.config;
    let lib = open_cli_library(a.library.as_ref(), &cfg)?;
    match a.cmd {
        PersistedWatcherCmd::List => {
            let ws = lib.list_watcher_specs()?;
            emit(j, &ws, || {
                println!("watchers={}", ws.len());
                for w in &ws {
                    println!(
                        "  {} enabled={} name={:?} sources={} dests={}",
                        w.id,
                        w.enabled,
                        w.name,
                        w.sources.len(),
                        w.dest_location_ids.len()
                    );
                }
            })
        }
        PersistedWatcherCmd::Add {
            name,
            id,
            sources,
            dests,
            trigger,
            filter,
            mode,
            template,
            ignore,
            quiescence_ms,
            poll_interval_ms,
            no_initial,
            disabled,
        } => {
            let wid = match id {
                Some(raw) => WatcherId::parse(&raw)?,
                None => {
                    let h = hash_bytes(name.as_bytes());
                    WatcherId::parse(&format!("watch-{}", &h.to_hex()[..12]))?
                }
            };
            let src_specs: Vec<WatcherSource> = sources
                .iter()
                .map(|s| {
                    Ok(WatcherSource {
                        location_id: LocationId::parse(s)?,
                        subpath: None,
                    })
                })
                .collect::<Result<_>>()?;
            let dest_ids: Vec<LocationId> = dests
                .iter()
                .map(|d| Ok(LocationId::parse(d)?))
                .collect::<Result<_>>()?;
            let mut ptx = cfg.transform.clone();
            if let Some(t) = template {
                ptx.template = t;
            }
            ptx.ignore.extend(ignore);
            let spec = WatcherSpec {
                id: wid,
                name,
                enabled: !disabled,
                sources: src_specs,
                trigger_mode: trigger.into(),
                filter_mode: filter.into(),
                quiescence_ms,
                poll_interval_ms,
                emit_initial: !no_initial,
                mode: mode.into(),
                dest_location_ids: dest_ids,
                path_transform: ptx,
                stamp_ingest_tags: true,
                resource_preset: cfg.transport.preset,
            };
            lib.upsert_watcher_spec(&spec)?;
            emit(j, &spec, || {
                println!("watcher {} saved (enabled={})", spec.id, spec.enabled);
            })
        }
        PersistedWatcherCmd::Enable { id } => {
            let wid = WatcherId::parse(&id)?;
            let spec = lib.set_watcher_enabled(&wid, true)?;
            emit(j, &spec, || {
                println!("watcher {} enabled", spec.id);
            })
        }
        PersistedWatcherCmd::Disable { id } => {
            let wid = WatcherId::parse(&id)?;
            let spec = lib.set_watcher_enabled(&wid, false)?;
            emit(j, &spec, || {
                println!("watcher {} disabled", spec.id);
            })
        }
        PersistedWatcherCmd::Remove { id } => {
            let wid = WatcherId::parse(&id)?;
            let removed = lib.delete_watcher_spec(&wid)?;
            let out = json!({ "watcher_id": wid, "removed": removed });
            emit(j, &out, || {
                println!("watcher {wid} removed={removed}");
            })
        }
        PersistedWatcherCmd::RunOnce { id } => {
            let wid = WatcherId::parse(&id)?;
            let spec = lib
                .get_watcher_spec(&wid)?
                .with_context(|| format!("watcher '{wid}' not found"))?;
            let mut src_locs = Vec::with_capacity(spec.sources.len());
            let mut src_uris = Vec::with_capacity(spec.sources.len());
            for ws in &spec.sources {
                let loc = lib
                    .get_location(&ws.location_id)?
                    .with_context(|| format!("source location '{}' not found", ws.location_id))?;
                src_uris.push(EndpointUri::parse(&loc.redacted_uri)?);
                src_locs.push((ws, loc));
            }
            let mut dest_uris = Vec::with_capacity(spec.dest_location_ids.len());
            for did in &spec.dest_location_ids {
                let loc = lib
                    .get_location(did)?
                    .with_context(|| format!("destination location '{did}' not found"))?;
                dest_uris.push(EndpointUri::parse(&loc.redacted_uri)?);
            }
            check_cross_origin_endpoints(&cfg, &src_uris, &dest_uris)?;

            let mut src_inputs = Vec::with_capacity(src_locs.len());
            for (ws, _) in &src_locs {
                let probed = lib.probe_location_presence(&ws.location_id, &cfg)?;
                let online = matches!(probed.reachability, ReachabilityState::Online { .. });
                let ep = if online {
                    let uri = EndpointUri::parse(&probed.redacted_uri)?;
                    open_source_with(&uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas).ok()
                } else {
                    None
                };
                src_inputs.push(WatcherSourceInput {
                    location_id: ws.location_id.clone(),
                    subpath: ws.subpath.clone(),
                    online,
                    endpoint: ep,
                });
            }
            let mut dest_inputs = Vec::with_capacity(dest_uris.len());
            for (did, uri) in spec.dest_location_ids.iter().zip(&dest_uris) {
                if spec.filter_mode == IngestFilterMode::Immediate {
                    let path_avail = is_dest_path_available(uri);
                    let probed = lib.probe_location_presence(did, &cfg)?;
                    let online = path_avail
                        && matches!(probed.reachability, ReachabilityState::Online { .. });
                    let ep = if online {
                        open_dest_with(uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas).ok()
                    } else {
                        None
                    };
                    dest_inputs.push(WatcherDestInput {
                        location_id: did.clone(),
                        uri: uri.clone(),
                        online: online && ep.is_some(),
                        endpoint: ep,
                    });
                } else {
                    dest_inputs.push(WatcherDestInput {
                        location_id: did.clone(),
                        uri: uri.clone(),
                        online: true,
                        endpoint: None,
                    });
                }
            }
            let mut tcfg = spec.resource_preset.config();
            tcfg.header_probe_bytes = cfg.transport.header_probe_bytes;
            tcfg.max_mbps = cfg.transport.max_mbps;
            tcfg.max_iops = cfg.transport.max_iops;
            tcfg.fast_copy = cfg.transport.fast_copy;
            let mut eng = TransportEngine::new(tcfg, Some(lib.seen_store().clone()))?;
            let obs = lib.ingest_bridge_observer(ReconcileIngestOptions {
                stamp_ingest_tags: spec.stamp_ingest_tags,
                watcher_id: Some(spec.id.as_str().to_owned()),
                ..Default::default()
            });
            eng.set_commit_observer(Some(obs.clone()));
            let res = run_watcher_spec_with_dests(
                &spec,
                &src_inputs,
                &dest_inputs,
                &eng,
                lib.seen_store(),
                None,
            )?;
            emit(j, &res, || {
                println!(
                    "watcher={} queued={} skipped={} errors={}",
                    res.watcher_id,
                    res.queued_for_filter.len(),
                    res.seen_skipped,
                    res.errors.len()
                );
            })?;
            let obs_errs = obs.errors();
            if !obs_errs.is_empty() {
                bail!("ingest bridge error(s): {}", obs_errs.join("; "));
            }
            if !res.errors.is_empty() {
                bail!("watcher sweep error(s): {}", res.errors.join("; "));
            }
            if let Some(ref rep) = res.transfer_report
                && rep.files_failed > 0
            {
                bail!("watcher transfer failed for {} file(s)", rep.files_failed);
            }
            Ok(())
        }
    }
}

fn cmd_cache(a: CacheArgs, j: bool) -> Result<()> {
    let cfg = load_cfg(&a.cfg)?.config;
    let lib = open_cli_library(a.library.as_ref(), &cfg)?;
    let cache_dir = a.cache_dir.unwrap_or_else(|| default_cache_dir(&lib));
    let max_bytes = a
        .max_bytes
        .or(cfg.library.read_through_cache_max_bytes)
        .unwrap_or(4 * 1024 * 1024 * 1024);
    let cache = lib.read_through_cache(&cache_dir, max_bytes)?;
    let wal = lib.wal_upload_queue()?;
    match a.cmd {
        CacheCmd::Status => {
            let pending = wal.list_pending()?;
            let status = cache.status(pending.len())?;
            let out = json!({ "cache": status, "pending_uploads": pending });
            emit(j, &out, || {
                println!(
                    "cache root={} used={}B/{}B entries={} pinned={}B pending_uploads={}",
                    status.cache_root,
                    status.used_bytes,
                    status.max_bytes,
                    status.entry_count,
                    status.pinned_bytes,
                    status.pending_uploads
                );
            })
        }
        CacheCmd::Prune { target_bytes } => {
            let rep = cache.prune(target_bytes.unwrap_or(max_bytes))?;
            emit(j, &rep, || {
                println!(
                    "pruned entries={} freed={}B remaining={}B pinned_retained={}B",
                    rep.evicted_entries,
                    rep.freed_bytes,
                    rep.remaining_bytes,
                    rep.pinned_bytes_retained
                );
            })
        }
        CacheCmd::Flush => {
            let pending_dests: Vec<_> = wal
                .list_pending()?
                .into_iter()
                .map(|r| r.dest_uri)
                .collect();
            check_cross_origin_endpoints(&cfg, &[], &pending_dests)?;
            let eng = TransportEngine::new(cfg.transport.clone(), Some(lib.seen_store().clone()))?;
            let rep = wal.flush_with(&eng, |uri| {
                if !is_dest_path_available(uri) {
                    return Err(TransferError::Io(
                        format!("destination path unavailable: {uri}"),
                        true,
                    ));
                }
                open_dest_with(uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas)
            })?;
            emit(j, &rep, || {
                println!(
                    "wal flush attempted={} succeeded={} failed={} remaining={}",
                    rep.attempted, rep.succeeded, rep.failed, rep.remaining_pending
                );
            })?;
            if rep.failed > 0 {
                bail!("{} WAL upload(s) failed", rep.failed);
            }
            Ok(())
        }
    }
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

    #[test]
    fn wave2c_cli_mn_endpoints_and_subcommands_roundtrip() {
        use clap::Parser;
        use std::fs;
        use tempfile::TempDir;

        #[derive(Parser)]
        struct TestIoCli {
            #[command(flatten)]
            io: IoArgs,
        }

        let dir = TempDir::new().unwrap();
        let lib_path = dir.path().join("lib.sqlite");
        let s1 = dir.path().join("s1");
        let s2 = dir.path().join("s2");
        let d1 = dir.path().join("d1");
        let d2 = dir.path().join("d2");
        fs::create_dir_all(&s1).unwrap();
        fs::create_dir_all(&s2).unwrap();
        let bytes = b"CLI-MN-DEDUP-PAYLOAD";
        fs::write(s1.join("A.DNG"), bytes).unwrap();
        fs::write(s2.join("B.DNG"), bytes).unwrap();

        // 1. `copy --from s1 --from s2 --to d1 --to d2 --library ...`
        let parsed_cp = TestIoCli::try_parse_from([
            "io",
            "copy",
            "--from",
            s1.to_str().unwrap(),
            "--from",
            s2.to_str().unwrap(),
            "--to",
            d1.to_str().unwrap(),
            "--to",
            d2.to_str().unwrap(),
            "--library",
            lib_path.to_str().unwrap(),
        ])
        .unwrap();
        cmd_io(parsed_cp.io, false).unwrap();
        assert!(d1.join("A.DNG").is_file());
        assert!(!d1.join("B.DNG").exists(), "deduped B.DNG should not write");
        assert!(d2.join("A.DNG").is_file());

        // 2. `locations {add, list, scan, tree, probe, rebind, remove}`
        for args in [
            vec![
                "io",
                "locations",
                "add",
                "Card1",
                s1.to_str().unwrap(),
                "--id",
                "loc-s1",
                "--volume-id",
                "UUID:7788",
                "--probe",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "add",
                "Dest1",
                d1.to_str().unwrap(),
                "--id",
                "loc-d1",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "scan",
                "loc-s1",
                "--hash",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "tree",
                "loc-s1",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "list",
                "--library",
                lib_path.to_str().unwrap(),
            ],
        ] {
            let cli = TestIoCli::try_parse_from(args).unwrap();
            cmd_io(cli.io, false).unwrap();
        }

        // 3. `watcher {add, list, disable, enable, run-once, remove}`
        for args in [
            vec![
                "io",
                "watcher",
                "add",
                "CardWatch",
                "--id",
                "w-cli",
                "--from",
                "loc-s1",
                "--to",
                "loc-d1",
                "--trigger",
                "on-mount",
                "--filter",
                "queue-human-filter",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "watcher",
                "disable",
                "w-cli",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "watcher",
                "enable",
                "w-cli",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "watcher",
                "run-once",
                "w-cli",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "watcher",
                "list",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "watcher",
                "remove",
                "w-cli",
                "--library",
                lib_path.to_str().unwrap(),
            ],
        ] {
            let cli = TestIoCli::try_parse_from(args).unwrap();
            cmd_io(cli.io, false).unwrap();
        }

        // 4. `cache {status, prune, flush}`
        let cache_dir = dir.path().join("cli_cache");
        {
            let lib = LibraryStore::open(&lib_path).unwrap();
            let cache = lib.read_through_cache(&cache_dir, 128).unwrap();
            let payload = vec![9u8; 64];
            cache
                .put_bytes(
                    hash_bytes(&payload),
                    CacheTier::FullOriginal,
                    &payload,
                    false,
                )
                .unwrap();
            let wal = lib.wal_upload_queue().unwrap();
            let wal_src = dir.path().join("wal_item.txt");
            fs::write(&wal_src, b"wal-flush-cli").unwrap();
            wal.enqueue(EnqueueWalUpload {
                id: Some("wal-cli-1".to_owned()),
                source_path: wal_src,
                asset_id: None,
                dest_uri: parse_uri(d2.to_str().unwrap()).unwrap(),
                dest_key: RelPath::parse("flushed/item.txt").unwrap(),
                collision: CollisionPolicy::Overwrite,
                expected_bytes: None,
                expected_blake3: None,
            })
            .unwrap();
        }
        for args in [
            vec![
                "io",
                "cache",
                "status",
                "--library",
                lib_path.to_str().unwrap(),
                "--cache-dir",
                cache_dir.to_str().unwrap(),
            ],
            vec![
                "io",
                "cache",
                "prune",
                "--target-bytes",
                "32",
                "--library",
                lib_path.to_str().unwrap(),
                "--cache-dir",
                cache_dir.to_str().unwrap(),
            ],
            vec![
                "io",
                "cache",
                "flush",
                "--library",
                lib_path.to_str().unwrap(),
                "--cache-dir",
                cache_dir.to_str().unwrap(),
            ],
        ] {
            let cli = TestIoCli::try_parse_from(args).unwrap();
            cmd_io(cli.io, false).unwrap();
        }
        assert!(d2.join("flushed/item.txt").is_file());

        // 5. `locations rebind` & `locations remove` & `move` M -> N
        let s1_moved = dir.path().join("s1_moved");
        fs::rename(&s1, &s1_moved).unwrap();
        for args in [
            vec![
                "io",
                "locations",
                "rebind",
                s1.to_str().unwrap(),
                s1_moved.to_str().unwrap(),
                "--volume-id",
                "UUID:7788",
                "--verify",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "remove",
                "loc-s1",
                "--library",
                lib_path.to_str().unwrap(),
            ],
        ] {
            let cli = TestIoCli::try_parse_from(args).unwrap();
            cmd_io(cli.io, false).unwrap();
        }

        let d3 = dir.path().join("d3");
        let mv_cli = TestIoCli::try_parse_from([
            "io",
            "move",
            s1_moved.to_str().unwrap(),
            s2.to_str().unwrap(),
            "--to",
            d3.to_str().unwrap(),
            "--library",
            lib_path.to_str().unwrap(),
        ])
        .unwrap();
        cmd_io(mv_cli.io, false).unwrap();
        assert!(!s1_moved.join("A.DNG").exists());
        assert!(!s2.join("B.DNG").exists());
        assert!(d3.join("A.DNG").is_file());
    }

    #[test]
    fn wave2c_r1_cross_origin_and_location_add_preserves_counts() {
        use clap::Parser;
        use tempfile::TempDir;

        #[derive(Parser)]
        struct TestIoCli {
            #[command(flatten)]
            io: IoArgs,
        }

        // Cross-origin --source-bearer-token-env must fail with the origin-isolation guard.
        let cli_http = TestIoCli::try_parse_from([
            "io",
            "plan",
            "--from",
            "https://a.example.com/1",
            "--from",
            "https://b.example.com/2",
            "--to",
            "/tmp/out",
            "--source-bearer-token-env",
            "TOK_A",
        ])
        .unwrap();
        let err_http = cmd_io(cli_http.io, false).unwrap_err().to_string();
        assert!(
            err_http.contains("refusing --source-bearer-token-env"),
            "unexpected err: {err_http}"
        );

        // Cross-origin --source-sftp-password-env must fail with the origin-isolation guard.
        let cli_sftp = TestIoCli::try_parse_from([
            "io",
            "plan",
            "--from",
            "sftp://nas1.local/share",
            "--from",
            "sftp://nas2.local/share",
            "--to",
            "/tmp/out",
            "--source-sftp-password-env",
            "PW_A",
        ])
        .unwrap();
        let err_sftp = cmd_io(cli_sftp.io, false).unwrap_err().to_string();
        assert!(
            err_sftp.contains("refusing --source-sftp-password-env"),
            "unexpected err: {err_sftp}"
        );

        // Cross-origin --source-smb-password-env must fail with the origin-isolation guard.
        let cli_smb = TestIoCli::try_parse_from([
            "io",
            "plan",
            "--from",
            "smb://nas1.local/share",
            "--from",
            "smb://nas2.local/share",
            "--to",
            "/tmp/out",
            "--source-smb-password-env",
            "PW_SMB",
        ])
        .unwrap();
        let err_smb = cmd_io(cli_smb.io, false).unwrap_err().to_string();
        assert!(
            err_smb.contains("refusing --source-smb-password-env"),
            "unexpected err: {err_smb}"
        );

        // `check_cross_origin_endpoints` rejects config-level SFTP password env across origins.
        let mut sftp_cfg = MudroomConfig::default();
        sftp_cfg.nas.sftp.password_env = Some("SFTP_PW".to_owned());
        let err_cfg = check_cross_origin_endpoints(
            &sftp_cfg,
            &[EndpointUri::parse("sftp://nas1.local/a").unwrap()],
            &[EndpointUri::parse("sftp://nas2.local/b").unwrap()],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_cfg.contains("refusing --sftp-password-env"),
            "unexpected err: {err_cfg}"
        );

        // `locations add` preserves existing indexed counts & last_online_ms.
        let dir = TempDir::new().unwrap();
        let lib_path = dir.path().join("lib.sqlite");
        let media = dir.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("P.DNG"), b"PAYLOAD").unwrap();
        for args in [
            vec![
                "io",
                "locations",
                "add",
                "Drive",
                media.to_str().unwrap(),
                "--id",
                "loc-drv",
                "--probe",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "scan",
                "loc-drv",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "add",
                "Drive Renamed",
                media.to_str().unwrap(),
                "--id",
                "loc-drv",
                "--library",
                lib_path.to_str().unwrap(),
            ],
        ] {
            let c = TestIoCli::try_parse_from(args).unwrap();
            cmd_io(c.io, false).unwrap();
        }
        let lib = LibraryStore::open(&lib_path).unwrap();
        let rec = lib
            .get_location(&LocationId::parse("loc-drv").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(rec.name, "Drive Renamed");
        assert_eq!(rec.indexed_file_count, 1);
        assert!(rec.last_online_ms.is_some());
    }

    #[test]
    fn cli_watcher_and_wal_flush_sync_when_paths_become_available() {
        use clap::Parser;
        use std::fs;
        use tempfile::TempDir;

        #[derive(Parser)]
        struct TestIoCli {
            #[command(flatten)]
            io: IoArgs,
        }

        let dir = TempDir::new().unwrap();
        let lib_path = dir.path().join("cli_sync.sqlite");
        let cache_dir = dir.path().join("cache");
        let src = dir.path().join("card");
        let d1 = dir.path().join("nvme");
        let d2 = dir.path().join("nas_unmounted");
        let wal_dest = dir.path().join("wal_unmounted");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&d1).unwrap();
        // Do NOT create d2 or wal_dest yet.

        let img_bytes = b"RAW-FRAME-CLI-SYNC-001";
        let img_hash = hash_bytes(img_bytes);
        fs::write(src.join("IMG_001.DNG"), img_bytes).unwrap();

        let wal_src = dir.path().join("sidecar.xmp");
        let wal_bytes = b"<xmp>offline-pending</xmp>";
        let wal_hash = hash_bytes(wal_bytes);
        fs::write(&wal_src, wal_bytes).unwrap();

        // Register locations + immediate move watcher + enqueue offline WAL upload.
        for args in [
            vec![
                "io",
                "locations",
                "add",
                "Card",
                src.to_str().unwrap(),
                "--id",
                "loc-card",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "add",
                "NVMe",
                d1.to_str().unwrap(),
                "--id",
                "loc-nvme",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "locations",
                "add",
                "NAS",
                d2.to_str().unwrap(),
                "--id",
                "loc-nas",
                "--library",
                lib_path.to_str().unwrap(),
            ],
            vec![
                "io",
                "watcher",
                "add",
                "ImmediateSync",
                "--id",
                "w-cli-sync",
                "--from",
                "loc-card",
                "--to",
                "loc-nvme",
                "--to",
                "loc-nas",
                "--filter",
                "immediate",
                "--mode",
                "move",
                "--library",
                lib_path.to_str().unwrap(),
            ],
        ] {
            let c = TestIoCli::try_parse_from(args).unwrap();
            cmd_io(c.io, false).unwrap();
        }

        {
            let lib = LibraryStore::open(&lib_path).unwrap();
            let wal = lib.wal_upload_queue().unwrap();
            wal.enqueue(EnqueueWalUpload {
                id: Some("wal-avail-1".to_owned()),
                source_path: wal_src,
                asset_id: Some(wal_hash),
                dest_uri: parse_uri(wal_dest.to_str().unwrap()).unwrap(),
                dest_key: RelPath::parse("2026/sidecar.xmp").unwrap(),
                collision: CollisionPolicy::Overwrite,
                expected_bytes: Some(wal_bytes.len() as u64),
                expected_blake3: Some(wal_hash),
            })
            .unwrap();
        }

        // 1. Run watcher while NAS (d2) is unavailable: d1 gets synced, d2 stub NOT created, source preserved.
        let run_partial = TestIoCli::try_parse_from([
            "io",
            "watcher",
            "run-once",
            "w-cli-sync",
            "--library",
            lib_path.to_str().unwrap(),
        ])
        .unwrap();
        cmd_io(run_partial.io, false).unwrap();
        assert_eq!(hash_file(&d1.join("IMG_001.DNG")).unwrap().0, img_hash);
        assert!(
            !d2.exists(),
            "must not create stub directory for unmounted dest"
        );
        assert!(
            src.join("IMG_001.DNG").exists(),
            "Move must not delete source while d2 is offline"
        );

        // 2. Flush WAL while wal_dest is unavailable -> fails cleanly, does NOT create stub dir, stays pending.
        let flush_offline = TestIoCli::try_parse_from([
            "io",
            "cache",
            "flush",
            "--library",
            lib_path.to_str().unwrap(),
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ])
        .unwrap();
        assert!(cmd_io(flush_offline.io, false).is_err());
        assert!(!wal_dest.exists());

        // 3. Now mount both d2 and wal_dest -> watcher catch-up syncs d2 & completes Move; WAL flush succeeds!
        fs::create_dir_all(&d2).unwrap();
        fs::create_dir_all(&wal_dest).unwrap();

        let run_catchup = TestIoCli::try_parse_from([
            "io",
            "watcher",
            "run-once",
            "w-cli-sync",
            "--library",
            lib_path.to_str().unwrap(),
        ])
        .unwrap();
        cmd_io(run_catchup.io, false).unwrap();
        assert_eq!(hash_file(&d2.join("IMG_001.DNG")).unwrap().0, img_hash);
        assert!(
            !src.join("IMG_001.DNG").exists(),
            "Move completes once all destinations are available"
        );

        let flush_online = TestIoCli::try_parse_from([
            "io",
            "cache",
            "flush",
            "--library",
            lib_path.to_str().unwrap(),
            "--cache-dir",
            cache_dir.to_str().unwrap(),
        ])
        .unwrap();
        cmd_io(flush_online.io, false).unwrap();
        assert_eq!(
            hash_file(&wal_dest.join("2026/sidecar.xmp")).unwrap().0,
            wal_hash
        );
    }
}
