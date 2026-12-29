#![forbid(unsafe_code)]

//! Thin command-line surface over `mudroom-core` and `mudroom-transport`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use mudroom_core::{
    CollisionPolicy, ConcurrencyHint, EndpointUri, JournalSummary, MudroomConfig, PathTransform,
    RelPath, TransferMode, TransferRecord, TransferStatus, WatchEventKind,
};
use mudroom_transport::{
    BatchConfig, BatchTransferRequest, BatchedJournal, EngineConfig, FileEndpoint, HttpConfig,
    HttpUploadMode, InMemorySeenCursor, RangeFallbackPolicy, SeenCursor, SourceEndpoint,
    SqliteJournal, TransferRequest, TransportEngine, WatchConfig, Watcher, open_dest, open_source,
};
use serde::Serialize;

#[derive(Parser, Debug)]
#[command(
    name = "mudroom",
    version,
    about = "Fast, bit-accurate photo transport and watcher CLI built on libimg"
)]
struct Cli {
    /// Emit structured JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Preview destination paths and collisions without copying bytes (dry run).
    Plan(PlanArgs),
    /// Copy entries from one source to one or more destinations (bit-accurate, 1-read).
    Copy(TransferArgs),
    /// Move entries from one source to one or more destinations (removes source only after all commit).
    Move(TransferArgs),
    /// Watch a local directory or remote HTTP index and transfer entries once quiescent.
    Watch(WatchArgs),
    /// Probe a remote (or local) object via ByteSource range reads without downloading the full file.
    PreviewRemote(PreviewRemoteArgs),
    /// Inspect SQLite WAL transport journal counts and recent transfers.
    Status(StatusArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CollisionArg {
    SkipIfSameHash,
    AutoSuffix,
    Overwrite,
    Fail,
}

impl From<CollisionArg> for CollisionPolicy {
    fn from(v: CollisionArg) -> Self {
        match v {
            CollisionArg::SkipIfSameHash => Self::SkipIfSameHash,
            CollisionArg::AutoSuffix => Self::AutoSuffix,
            CollisionArg::Overwrite => Self::Overwrite,
            CollisionArg::Fail => Self::Fail,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum UploadModeArg {
    Put,
    Post,
    WebdavMove,
}

impl From<UploadModeArg> for HttpUploadMode {
    fn from(v: UploadModeArg) -> Self {
        match v {
            UploadModeArg::Put => Self::Put,
            UploadModeArg::Post => Self::Post,
            UploadModeArg::WebdavMove => Self::WebDavMove,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StatusArg {
    Pending,
    InProgress,
    Committed,
    Skipped,
    Failed,
}

impl From<StatusArg> for TransferStatus {
    fn from(v: StatusArg) -> Self {
        match v {
            StatusArg::Pending => Self::Pending,
            StatusArg::InProgress => Self::InProgress,
            StatusArg::Committed => Self::Committed,
            StatusArg::Skipped => Self::Skipped,
            StatusArg::Failed => Self::Failed,
        }
    }
}

#[derive(Args, Debug, Clone)]
struct CommonArgs {
    /// Source endpoint URI (`file://`, `http://`, `https://`) or local path.
    source: String,

    /// One or more destination endpoint URIs or local paths.
    #[arg(required = true)]
    destinations: Vec<String>,

    /// Optional `.mudroom.toml` configuration file.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Override destination path template (e.g. `{yyyy}/{mm}/{dd}/{camera}/{stem}.{ext_lower}`).
    #[arg(long)]
    template: Option<String>,

    /// Additional ignore glob pattern (repeatable).
    #[arg(long)]
    ignore: Vec<String>,

    /// Destination collision policy.
    #[arg(long, value_enum)]
    collision: Option<CollisionArg>,

    /// Path to SQLite WAL transport journal database.
    #[arg(long)]
    db: Option<PathBuf>,

    /// Environment variable name holding an HTTP Bearer token when all HTTP
    /// endpoints share a single origin (never pass secrets in argv).
    #[arg(
        long,
        conflicts_with_all = ["source_bearer_token_env", "dest_bearer_token_env"]
    )]
    bearer_token_env: Option<String>,

    /// Environment variable name holding an HTTP Bearer token for the source only.
    #[arg(long)]
    source_bearer_token_env: Option<String>,

    /// Environment variable name holding an HTTP Bearer token for HTTP destinations
    /// (rejected if destinations span multiple distinct HTTP origins).
    #[arg(long)]
    dest_bearer_token_env: Option<String>,

    /// HTTP destination upload strategy.
    #[arg(long, value_enum, default_value_t = UploadModeArg::Put)]
    upload_mode: UploadModeArg,

    /// Issue WebDAV `MKCOL` for parent directories before HTTP upload.
    #[arg(long)]
    webdav_mkcol: bool,

    /// Force sequential source reads (1–2, recommended for SD cards/HDDs; e.g. `--sequential` or `--sequential=2`).
    #[arg(long, num_args = 0..=1, require_equals = true, conflicts_with = "concurrency")]
    sequential: Option<Option<u8>>,

    /// Override parallel source read concurrency (1–32).
    #[arg(long)]
    concurrency: Option<usize>,
}

#[derive(Args, Debug)]
struct PlanArgs {
    #[command(flatten)]
    common: CommonArgs,

    /// Read bounded file headers to populate EXIF `{camera}` and `{yyyy}/{mm}/{dd}`.
    #[arg(long)]
    probe_headers: bool,

    /// Plan as a move operation instead of copy.
    #[arg(long, name = "move")]
    move_mode: bool,
}

#[derive(Args, Debug)]
struct TransferArgs {
    #[command(flatten)]
    common: CommonArgs,

    /// Re-transfer even if the SQLite journal marks a destination already committed.
    #[arg(long)]
    no_resume: bool,

    /// Preview the plan without writing any destination files.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args, Debug)]
struct WatchArgs {
    #[command(flatten)]
    common: CommonArgs,

    /// Quiescence debounce window in milliseconds.
    #[arg(long)]
    quiescence_ms: Option<u64>,

    /// Remote HTTP listing poll interval in milliseconds.
    #[arg(long)]
    poll_interval_ms: Option<u64>,

    /// Remove source objects after every destination commits.
    #[arg(long, name = "move")]
    move_mode: bool,

    /// Exit cleanly after processing this many watch events.
    #[arg(long)]
    max_events: Option<usize>,

    /// Exit cleanly after this many milliseconds.
    #[arg(long)]
    timeout_ms: Option<u64>,
}

#[derive(Args, Debug)]
struct PreviewRemoteArgs {
    /// Full object URI (e.g. `https://example.com/photos/a.jpg`) or base URI when `--key` is set.
    uri: String,

    /// Optional relative key beneath `uri`.
    #[arg(long)]
    key: Option<String>,

    /// Maximum leading bytes to range-read for the header/EXIF probe.
    #[arg(long, default_value_t = 65_536)]
    probe_bytes: usize,

    /// Allow buffering the full object up to this many bytes if the server lacks `Range` support.
    #[arg(long)]
    range_fallback_max_bytes: Option<u64>,

    /// Environment variable name holding an HTTP Bearer token.
    #[arg(long)]
    bearer_token_env: Option<String>,
}

#[derive(Args, Debug)]
struct StatusArgs {
    /// Path to SQLite WAL transport journal database.
    #[arg(long)]
    db: PathBuf,

    /// Optional transfer status filter.
    #[arg(long, value_enum)]
    status: Option<StatusArg>,

    /// Maximum transfer rows returned.
    #[arg(long, default_value_t = 50)]
    limit: usize,
}

#[derive(Serialize)]
struct StatusOutput {
    journal_mode: String,
    summary: JournalSummary,
    transfers: Vec<TransferRecord>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn run(cli: Cli) -> Result<bool> {
    match cli.command {
        Command::Plan(args) => {
            let mode = if args.move_mode {
                TransferMode::Move
            } else {
                TransferMode::Copy
            };
            cmd_plan(&args.common, mode, args.probe_headers, cli.json)?;
            Ok(true)
        }
        Command::Copy(args) => cmd_transfer(args, TransferMode::Copy, cli.json),
        Command::Move(args) => cmd_transfer(args, TransferMode::Move, cli.json),
        Command::Watch(args) => cmd_watch(args, cli.json),
        Command::PreviewRemote(args) => {
            cmd_preview_remote(args, cli.json)?;
            Ok(true)
        }
        Command::Status(args) => {
            cmd_status(args, cli.json)?;
            Ok(true)
        }
    }
}

fn parse_endpoint_arg(raw: &str) -> Result<EndpointUri> {
    if raw.contains("://") {
        Ok(EndpointUri::parse(raw)?)
    } else {
        let ep = FileEndpoint::from_path(raw)?;
        Ok(SourceEndpoint::uri(&ep).clone())
    }
}

fn load_config(common: &CommonArgs) -> Result<MudroomConfig> {
    let mut cfg = match &common.config {
        Some(path) => {
            let text = fs::read_to_string(path)
                .with_context(|| format!("read config {}", path.display()))?;
            MudroomConfig::from_toml_str(&text)?
        }
        None => MudroomConfig::default(),
    };
    if let Some(ref tpl) = common.template {
        cfg.transform.template.clone_from(tpl);
    }
    cfg.transform.ignore.extend(common.ignore.iter().cloned());
    if let Some(col) = common.collision {
        cfg.transform.collision = col.into();
    }
    if let Some(seq) = common.sequential {
        cfg.transport.source_concurrency = Some(ConcurrencyHint::Sequential(seq.unwrap_or(1)));
    } else if let Some(par) = common.concurrency {
        cfg.transport.source_concurrency = Some(ConcurrencyHint::Parallel(par));
    }
    cfg.validate()?;
    Ok(cfg)
}

fn open_journal(db: Option<&Path>) -> Result<(Option<SqliteJournal>, Option<Arc<BatchedJournal>>)> {
    let Some(path) = db else {
        return Ok((None, None));
    };
    let store =
        SqliteJournal::open(path).with_context(|| format!("open journal {}", path.display()))?;
    let journal = Arc::new(store.batched(BatchConfig::default())?);
    Ok((Some(store), Some(journal)))
}

fn distinct_http_origins<'a>(uris: impl IntoIterator<Item = &'a EndpointUri>) -> BTreeSet<String> {
    uris.into_iter()
        .filter_map(EndpointUri::http_origin)
        .map(|(scheme, host, port)| format!("{}://{host}:{port}", scheme.as_str()))
        .collect()
}

type OpenedEndpoints = (
    Arc<dyn mudroom_transport::SourceEndpoint>,
    Vec<Arc<dyn mudroom_transport::DestEndpoint>>,
);

fn open_endpoints(common: &CommonArgs) -> Result<OpenedEndpoints> {
    let src_uri = parse_endpoint_arg(&common.source)?;
    let dest_uris = common
        .destinations
        .iter()
        .map(|d| parse_endpoint_arg(d))
        .collect::<Result<Vec<_>>>()?;

    let (src_token_env, dest_token_env) = if let Some(ref shared) = common.bearer_token_env {
        let origins = distinct_http_origins(std::iter::once(&src_uri).chain(dest_uris.iter()));
        if origins.len() > 1 {
            let list: Vec<_> = origins.into_iter().collect();
            anyhow::bail!(
                "--bearer-token-env cannot be shared across multiple distinct HTTP origins ({}); \
                 use --source-bearer-token-env and/or --dest-bearer-token-env",
                list.join(", ")
            );
        }
        (Some(shared.clone()), Some(shared.clone()))
    } else {
        if common.dest_bearer_token_env.is_some() {
            let dest_origins = distinct_http_origins(dest_uris.iter());
            if dest_origins.len() > 1 {
                let list: Vec<_> = dest_origins.into_iter().collect();
                anyhow::bail!(
                    "--dest-bearer-token-env cannot be shared across multiple distinct HTTP \
                     destination origins ({})",
                    list.join(", ")
                );
            }
        }
        (
            common.source_bearer_token_env.clone(),
            common.dest_bearer_token_env.clone(),
        )
    };

    let src_http = HttpConfig {
        upload_mode: common.upload_mode.into(),
        webdav_mkcol: common.webdav_mkcol,
        bearer_token_env: src_token_env,
        ..HttpConfig::default()
    };
    let dest_http = HttpConfig {
        upload_mode: common.upload_mode.into(),
        webdav_mkcol: common.webdav_mkcol,
        bearer_token_env: dest_token_env,
        ..HttpConfig::default()
    };

    let source = open_source(&src_uri, &src_http)?;
    let dests = dest_uris
        .iter()
        .map(|u| Ok(open_dest(u, &dest_http)?))
        .collect::<Result<Vec<_>>>()?;
    Ok((source, dests))
}

fn build_engine_config(
    cfg: &MudroomConfig,
    source: &dyn mudroom_transport::SourceEndpoint,
) -> EngineConfig {
    let default_cfg = EngineConfig::default();
    let effective_src = cfg
        .transport
        .source_concurrency
        .unwrap_or_else(|| source.concurrency_hint())
        .effective_limit();
    EngineConfig {
        header_ring_bytes: cfg.transport.header_ring_bytes,
        chunk_bytes: cfg.transport.chunk_bytes,
        in_flight_chunks: cfg.transport.in_flight_chunks,
        cpu_threads: cfg.transport.cpu_threads,
        bulk_workers: default_cfg.bulk_workers.max(effective_src),
        source_concurrency_override: cfg.transport.source_concurrency,
        ..default_cfg
    }
}

fn cmd_plan(
    common: &CommonArgs,
    mode: TransferMode,
    probe_headers: bool,
    json: bool,
) -> Result<()> {
    let cfg = load_config(common)?;
    let transform = PathTransform::compile(cfg.transform.clone())?;
    let (source, dests) = open_endpoints(common)?;
    // `plan` is strictly read-only: never create a missing journal database.
    let existing_db = common.db.as_deref().filter(|p| p.exists());
    let (_, journal) = open_journal(existing_db)?;
    let engine = TransportEngine::new(build_engine_config(&cfg, source.as_ref()), journal)?;
    let plan = engine.plan(source.as_ref(), &dests, &transform, mode, probe_headers)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        println!(
            "plan ({mode:?}): {} item(s), {} skipped, {} known bytes",
            plan.items.len(),
            plan.skipped.len(),
            plan.total_known_bytes
        );
        for item in &plan.items {
            for d in &item.destinations {
                let tag = if d.already_committed {
                    " [already committed]"
                } else if item.hash_pending {
                    " [hash pending]"
                } else {
                    ""
                };
                println!(
                    "  {} -> {}/{}{tag}",
                    item.source_entry.key, d.endpoint, d.dest_key
                );
            }
        }
    }
    Ok(())
}

fn cmd_transfer(args: TransferArgs, mode: TransferMode, json: bool) -> Result<bool> {
    if args.dry_run {
        cmd_plan(&args.common, mode, false, json)?;
        return Ok(true);
    }
    let cfg = load_config(&args.common)?;
    let transform = Arc::new(PathTransform::compile(cfg.transform.clone())?);
    let (source, dests) = open_endpoints(&args.common)?;
    let (_, journal) = open_journal(args.common.db.as_deref())?;
    let engine = TransportEngine::new(build_engine_config(&cfg, source.as_ref()), journal)?;

    let report = engine.transfer_batch(BatchTransferRequest {
        source,
        destinations: dests,
        entries: None,
        transform,
        mode,
        resume: !args.no_resume,
        progress: None,
    })?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "{mode:?}: {} succeeded, {} failed, {} ignored, {} bytes read",
            report.files_succeeded,
            report.files_failed,
            report.files_ignored,
            report.total_bytes_read
        );
        for f in &report.files {
            if !f.is_ok() {
                if let Some(ref e) = f.error {
                    eprintln!("  FAIL {}: {e}", f.source_key);
                }
                for d in &f.destinations {
                    if let Some(ref e) = d.error {
                        eprintln!("  FAIL {} -> {}: {e}", f.source_key, d.dest_uri);
                    }
                }
            }
        }
    }
    Ok(report.files_failed == 0)
}

fn cmd_watch(args: WatchArgs, json: bool) -> Result<bool> {
    let cfg = load_config(&args.common)?;
    let transform = Arc::new(PathTransform::compile(cfg.transform.clone())?);
    let (source, dests) = open_endpoints(&args.common)?;
    let (store, journal) = open_journal(args.common.db.as_deref())?;
    let cursor: Arc<dyn SeenCursor> = match store {
        Some(s) => Arc::new(s),
        None => Arc::new(InMemorySeenCursor::default()),
    };
    let engine = TransportEngine::new(build_engine_config(&cfg, source.as_ref()), journal)?;

    let quiescence = Duration::from_millis(args.quiescence_ms.unwrap_or(cfg.watch.quiescence_ms));
    let poll_interval =
        Duration::from_millis(args.poll_interval_ms.unwrap_or(cfg.watch.poll_interval_ms));
    let check_interval =
        (quiescence / 4).clamp(Duration::from_millis(10), Duration::from_millis(50));
    let watch_cfg = WatchConfig {
        quiescence,
        poll_interval,
        check_interval,
        ..WatchConfig::default()
    };

    let mode = if args.move_mode {
        TransferMode::Move
    } else {
        TransferMode::Copy
    };
    let watcher = Watcher::start(Arc::clone(&source), watch_cfg, cursor)?;
    let deadline = args
        .timeout_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let mut processed = 0usize;
    let mut seq = cfg.transform.seq_start;
    let mut all_ok = true;

    loop {
        if let Some(max) = args.max_events
            && processed >= max
        {
            break;
        }
        let wait = match deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                rem.min(Duration::from_millis(100))
            }
            None => Duration::from_millis(100),
        };

        while let Ok(err) = watcher.errors().try_recv() {
            eprintln!("watch warning: {err}");
        }

        let ev = match watcher.events().recv_timeout(wait) {
            Ok(ev) => ev,
            Err(err) if err.is_disconnected() => break,
            Err(_) => continue,
        };
        processed += 1;

        match ev.kind {
            WatchEventKind::Removed => {
                watcher.mark_removed(&ev.entry.key)?;
                if json {
                    println!("{}", serde_json::to_string(&ev)?);
                } else {
                    println!("removed: {}", ev.entry.key);
                }
            }
            WatchEventKind::Created | WatchEventKind::Modified => {
                let report = match engine.transfer_one(TransferRequest {
                    source: Arc::clone(&source),
                    destinations: dests.clone(),
                    entry: ev.entry.clone(),
                    transform: Arc::clone(&transform),
                    mode,
                    sequence: seq,
                    resume: true,
                    progress: None,
                }) {
                    Ok(r) => r,
                    Err(err) => {
                        all_ok = false;
                        eprintln!("watch error ({}): {err}", ev.entry.key);
                        continue;
                    }
                };
                if !report.ignored {
                    seq = seq.saturating_add(1);
                }
                if report.is_ok() {
                    watcher.mark_seen(&ev.entry, report.blake3)?;
                } else {
                    all_ok = false;
                }
                if json {
                    println!("{}", serde_json::to_string(&report)?);
                } else {
                    println!(
                        "{:?}: {} ({} bytes, ok={})",
                        ev.kind,
                        report.source_key,
                        report.bytes_read,
                        report.is_ok()
                    );
                }
            }
        }
    }

    watcher.stop();
    Ok(all_ok)
}

fn split_object_uri(raw: &str, explicit_key: Option<&str>) -> Result<(EndpointUri, RelPath)> {
    let uri = parse_endpoint_arg(raw)?;
    if let Some(k) = explicit_key {
        return Ok((uri, RelPath::parse(k)?));
    }
    uri.split_last_segment()
        .with_context(|| format!("pass --key <relative-path> for URI '{uri}'"))
}

fn cmd_preview_remote(args: PreviewRemoteArgs, json: bool) -> Result<()> {
    let (base_uri, key) = split_object_uri(&args.uri, args.key.as_deref())?;
    let http_cfg = HttpConfig {
        range_fallback: match args.range_fallback_max_bytes {
            Some(max_bytes) => RangeFallbackPolicy::BufferFull { max_bytes },
            None => RangeFallbackPolicy::Fail,
        },
        bearer_token_env: args.bearer_token_env,
        prefetch_bytes: 0,
        ..HttpConfig::default()
    };
    let source = open_source(&base_uri, &http_cfg)?;
    let engine = TransportEngine::new(EngineConfig::default(), None)?;
    let report = engine.preview_remote(source, key, args.probe_bytes)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "{}/{}: size={:?} seekable={} read={}B requests={} header_blake3_8={} camera={:?}",
            report.source,
            report.key,
            report.size_bytes,
            report.seekable,
            report.probe_bytes_read,
            report.range_requests,
            report.header_blake3_8,
            report.capture.camera_label()
        );
    }
    Ok(())
}

fn cmd_status(args: StatusArgs, json: bool) -> Result<()> {
    if !args.db.exists() {
        anyhow::bail!("journal database does not exist: {}", args.db.display());
    }
    let store = SqliteJournal::open(&args.db)
        .with_context(|| format!("open journal {}", args.db.display()))?;
    let journal_mode = store.journal_mode()?;
    let summary = store.summary()?;
    let transfers = store.list_transfers(args.status.map(Into::into), args.limit)?;
    let out = StatusOutput {
        journal_mode,
        summary,
        transfers,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "db={} mode={} seen={} committed={} skipped={} failed={} (retryable={}) pending={} in_progress={}",
            args.db.display(),
            out.journal_mode,
            out.summary.seen_entries,
            out.summary.committed,
            out.summary.skipped,
            out.summary.failed,
            out.summary.retryable_failed,
            out.summary.pending,
            out.summary.in_progress,
        );
        for t in &out.transfers {
            println!(
                "  [{}] {} -> {}/{} ({}B, attempts={})",
                t.status, t.source_key, t.dest_uri, t.dest_key, t.bytes_written, t.attempts
            );
        }
    }
    Ok(())
}
