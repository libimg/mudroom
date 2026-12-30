use std::time::{Duration, Instant};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use mudroom_catalog::{
    LibraryIngestObserver, LibraryStore, ReconcileIngestOptions, resolve_library_path,
};
use mudroom_core::*;
use mudroom_io::bench::{BenchConfig, run_bench};
use mudroom_io::*;
use serde_json::{json, to_string};

use crate::config::{ConfigArgs, load_cfg};
use crate::style::{Spinner, Theme};
use crate::{CloudArgs, NasArgs, check_azure_accounts, emit, parse_uri};

const IO_EXAMPLES: &str = "\
Examples:
  mud io plan file:///card file:///archive --template \"{yyyy}/{mm}/{dd}/{stem}.{ext_lower}\"
  mud io copy file:///card file:///nvme file:///backup --db ./mudroom.db
  mud io move file:///drop file:///archive --ignore \"*.tmp\"
  mud io watch file:///drop file:///archive --quiescence-ms 500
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
    /// Copy files from one source to one or more destinations.
    #[command(visible_alias = "cp")]
    Copy(Common),
    /// Copy files and remove source only after all destinations commit.
    #[command(visible_alias = "mv")]
    Move(Common),
    /// Watch a source for stabilized files and transfer them.
    Watch(WatchArgs),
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
    src: String,
    #[arg(required = true)]
    dests: Vec<String>,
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
    src: EndpointUri,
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
        let src = parse_uri(&c.src)?;
        let dests: Vec<_> = c
            .dests
            .iter()
            .map(|d| parse_uri(d))
            .collect::<Result<_>>()?;
        check_azure_accounts(&cfg.cloud.azure, &src, &dests)?;
        let (src_http, dst_http) = http_cfgs(c, &src, &dests)?;
        let (src_nas, dst_nas) = nas_cfgs(c, &cfg.nas, &src, &dests)?;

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
            src,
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

fn cmd_plan(a: PlanArgs, j: bool) -> Result<()> {
    let sp = Spinner::start_if(!j, "Planning transfer...");
    let s = Session::open(&a.c, false, false)?;
    let src = s.open_src()?;
    let (m, res, ph) = (mode_of(a.r#move), !a.c.no_resume, a.probe_headers);
    let p = s.eng.plan(&*src, &s.dests, &s.tx, m, res, ph)?;
    sp.finish_clear();
    emit(j, &p, || {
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
    })
}
fn cmd_batch(c: Common, mode: TransferMode, j: bool) -> Result<()> {
    let label = match mode {
        TransferMode::Copy => "Copying media...",
        TransferMode::Move => "Moving media...",
    };
    let sp = Spinner::start_if(!j, label);
    let s = Session::open(&c, true, true)?;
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
    Ok(())
}
fn cmd_watch(a: WatchArgs, j: bool) -> Result<()> {
    let s = Session::open(&a.c, true, true)?;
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
