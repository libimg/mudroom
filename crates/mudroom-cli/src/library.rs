use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::{
    ActorId, EditConflictPolicy, LibraryInitOptions, LibraryMergeOptions, LibraryMigrateOptions,
    LibrarySplitOptions, LibraryStatus, LibraryStore, MigrateTarget, MirrorDirection,
    MirrorSyncReport, RepoRemoteRecord, SplitMode, clone_from_remote, gc_store,
    local_sqlite_path_for, pull_from_remote, resolve_library_path,
};
use mudroom_core::{RepoBackendKind, RepoRemote, RepoRole, RepoSyncStatus, redact_uri_credentials};
use serde::Serialize;

use crate::catalog::build_catalog_redactor_with_extra;
use crate::config::{ConfigArgs, load_cfg};
use crate::emit;
use crate::style::{Spinner, Theme};

const LIBRARY_EXAMPLES: &str = "\
Examples:
  mud lib init
  mud lib status --json
  mud lib open ./my-studio.sqlite
  mud lib remote add origin s3://studio-archive/mudroom-lib --auth-env AWS_SECRET_ACCESS_KEY
  mud lib push origin
  mud lib pull origin
  mud lib sync --all
  mud lib clone s3://studio-archive/mudroom-lib ./studio/library.sqlite
  mud lib gc origin
  mud lib migrate --rebind-prefix file:///Volumes/Old=file:///mnt/nas --dry-run
  mud lib split --query \"rating:>=3\" --out ./field.sqlite --mode checkout-slice
  mud lib merge ./field.sqlite --edit-conflict preserve-virtual-copy";

#[derive(Args)]
#[command(after_help = LIBRARY_EXAMPLES)]
pub(crate) struct LibraryArgs {
    /// Override Library SQLite path (defaults to `MUDROOM_LIBRARY` -> `./.mudroom/library.sqlite` -> `[library].library_path` -> `$XDG_DATA_HOME/mudroom/library.sqlite`).
    #[arg(long, visible_alias = "lib", global = true, value_name = "PATH")]
    pub library: Option<PathBuf>,
    #[command(flatten)]
    pub cfg: ConfigArgs,
    #[command(subcommand)]
    pub cmd: LibraryCmd,
}

#[derive(Subcommand)]
pub(crate) enum LibraryCmd {
    /// Initialize a local zero-config SQLite Library (`library.sqlite` + sibling `local.sqlite`).
    Init(InitArgs),
    /// Show Library identity, `library.sqlite` + `local.sqlite` paths, I/O & catalog counts, pending local events, and remote sync status.
    Status(StatusArgs),
    /// Open (or auto-create) a local SQLite Library and print its status.
    Open(OpenArgs),
    /// Manage Library remotes (`add`, `list`, `remove`).
    Remote(RemoteArgs),
    /// Clone a remote op-file Library (`ops/` + `ckpt/`) into a local SQLite Library.
    Clone(CloneArgs),
    /// Push local unflushed events as immutable gzipped NDJSON op-files to a remote (or --all).
    Push(SyncDirArgs),
    /// Pull remote checkpoints/op-files into the local SQLite Library (or --all).
    Pull(PullArgs),
    /// Bidirectionally sync with a named remote (or --all).
    Sync(SyncDirArgs),
    /// Compact remote 256-shard checkpoints (`ckpt/`) and prune flushed local event/op caches.
    Gc(GcArgs),
    /// Migrate a Library across SQLite or rebind storage path prefixes.
    Migrate(MigrateArgs),
    /// Merge one or more Libraries or external catalogs into the target Library.
    Merge(MergeArgs),
    /// Extract a scoped sub-Library (`checkout-slice` or `archive-extract`).
    Split(SplitArgs),
}

#[derive(Args)]
pub(crate) struct InitArgs {
    /// Optional path to initialize (overrides --library when provided).
    path: Option<PathBuf>,
    /// Logical catalog ID (default: mudroom).
    #[arg(long)]
    catalog_id: Option<String>,
    /// Device actor ID for CRDT events and op-file partitioning.
    #[arg(long)]
    actor: Option<String>,
    /// Overwrite an existing Library SQLite file.
    #[arg(long)]
    force: bool,
}

#[derive(Args, Default)]
pub(crate) struct StatusArgs {
    /// Check remote ahead/behind status for a specific remote.
    #[arg(long)]
    remote: Option<String>,
    /// Skip remote reachability probes (local-only status).
    #[arg(long)]
    offline: bool,
}

#[derive(Args)]
pub(crate) struct OpenArgs {
    /// Optional path to open (overrides --library when provided).
    path: Option<PathBuf>,
    #[arg(long)]
    catalog_id: Option<String>,
    #[arg(long)]
    actor: Option<String>,
}

#[derive(Args)]
pub(crate) struct RemoteArgs {
    #[command(subcommand)]
    pub cmd: RemoteCmd,
}

#[derive(Subcommand)]
pub(crate) enum RemoteCmd {
    /// Register or update a named Library remote.
    Add {
        name: String,
        uri: String,
        #[arg(long)]
        catalog_id: Option<String>,
        #[arg(long, value_enum, default_value_t = RepoRoleArg::ReadWriteMirror)]
        role: RepoRoleArg,
        /// Environment variable holding password/token (never plaintext secrets).
        #[arg(long)]
        auth_env: Option<String>,
        #[arg(long)]
        auto_sync: bool,
        #[arg(long, default_value_t = 100)]
        priority: u16,
    },
    /// List configured Library remotes.
    List,
    /// Remove a configured Library remote.
    Remove { name: String },
}

#[derive(Args)]
pub(crate) struct CloneArgs {
    /// Remote Library URI (`file://`, `s3://`, `gcs://`, `az://`, `sftp://`, `smb://`, ...).
    uri: String,
    /// Destination `library.sqlite` path (defaults to resolved library path).
    dest: Option<PathBuf>,
    #[arg(long)]
    catalog_id: Option<String>,
    #[arg(long)]
    actor: Option<String>,
    /// Remote name to register on the cloned Library.
    #[arg(long, default_value = "origin")]
    remote_name: String,
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
pub(crate) struct SyncDirArgs {
    /// Remote name (defaults to the sole configured remote or use `--all`).
    name: Option<String>,
    /// Sync with all configured remotes.
    #[arg(long)]
    all: bool,
}

#[derive(Args)]
pub(crate) struct PullArgs {
    /// Remote name (defaults to the sole configured remote or use `--all`).
    name: Option<String>,
    /// Pull from all configured remotes.
    #[arg(long)]
    all: bool,
    /// Rebuild `library.sqlite` from remote checkpoints + op-files (preserves `local.sqlite`).
    #[arg(long)]
    rebuild: bool,
}

#[derive(Args)]
pub(crate) struct GcArgs {
    /// Optional remote to write a compacted 256-shard checkpoint to before pruning local state.
    remote: Option<String>,
    /// Minimum age in seconds before pruning covered remote op-files (default 24h; 0 = prune immediately).
    #[arg(long, default_value_t = 86_400)]
    grace_secs: u64,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum RepoRoleArg {
    PrimaryHub,
    #[default]
    ReadWriteMirror,
    ReadOnlyMirror,
}

impl From<RepoRoleArg> for RepoRole {
    fn from(v: RepoRoleArg) -> Self {
        match v {
            RepoRoleArg::PrimaryHub => Self::PrimaryHub,
            RepoRoleArg::ReadWriteMirror => Self::ReadWriteMirror,
            RepoRoleArg::ReadOnlyMirror => Self::ReadOnlyMirror,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum MigrateToArg {
    Sqlite,
    InPlace,
}

#[derive(Args)]
pub(crate) struct MigrateArgs {
    /// Target backend (`sqlite` or `in-place`).
    #[arg(long, value_enum)]
    to: Option<MigrateToArg>,
    /// Target SQLite file path.
    #[arg(long)]
    target: Option<String>,
    /// Rewrite storage URI/path prefixes (`<from>=<to>`, repeatable).
    #[arg(long = "rebind-prefix", value_name = "FROM=TO")]
    rebind_prefixes: Vec<String>,
    /// Verify reachable file:// targets (`byte_len`, `blake3`) before committing prefix rebinds.
    #[arg(long)]
    verify: bool,
    /// Overwrite an existing target file/checkout.
    #[arg(long)]
    force: bool,
    /// Preview counts without mutating source or target.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum EditConflictArg {
    #[default]
    PreserveVirtualCopy,
    HlcLww,
}

impl From<EditConflictArg> for EditConflictPolicy {
    fn from(v: EditConflictArg) -> Self {
        match v {
            EditConflictArg::PreserveVirtualCopy => Self::PreserveAsVirtualCopy,
            EditConflictArg::HlcLww => Self::HlcLww,
        }
    }
}

#[derive(Args)]
pub(crate) struct MergeArgs {
    /// One or more source `library.sqlite` or catalog files to merge in.
    #[arg(required = true)]
    others: Vec<PathBuf>,
    /// Optional separate output SQLite Library path (defaults to merging into the active Library).
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = EditConflictArg::PreserveVirtualCopy)]
    edit_conflict: EditConflictArg,
    #[arg(long)]
    merge_collections_by_name: bool,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum SplitModeArg {
    #[default]
    CheckoutSlice,
    ArchiveExtract,
}

impl From<SplitModeArg> for SplitMode {
    fn from(v: SplitModeArg) -> Self {
        match v {
            SplitModeArg::CheckoutSlice => Self::CheckoutSlice,
            SplitModeArg::ArchiveExtract => Self::ArchiveExtract,
        }
    }
}

#[derive(Args)]
pub(crate) struct SplitArgs {
    /// Output path for the extracted sub-Library SQLite file.
    #[arg(long)]
    out: PathBuf,
    /// Optional `search_dsl` filter selecting assets to include (omit to include all).
    #[arg(long)]
    query: Option<String>,
    #[arg(long, value_enum, default_value_t = SplitModeArg::CheckoutSlice)]
    mode: SplitModeArg,
    /// Assign an explicit ActorId for the extracted sub-Library.
    #[arg(long)]
    actor: Option<String>,
    /// Tombstone extracted assets from the source Library (`archive-extract` only).
    #[arg(long)]
    prune_source: bool,
    /// Overwrite an existing output file.
    #[arg(long)]
    force: bool,
    /// Preview extracted counts without writing files.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Serialize)]
struct LibraryStatusReport {
    #[serde(flatten)]
    library: LibraryStatus,
    local_sqlite_path: Option<PathBuf>,
    pending_local_events: usize,
    remotes: Vec<RepoSyncStatus>,
}

#[derive(Serialize)]
struct RemoteListReport {
    library_id: String,
    remotes: Vec<RepoRemoteRecord>,
}

#[derive(Serialize)]
struct RemoteRemoveReport {
    name: String,
    removed: bool,
}

pub(crate) fn cmd_library(args: LibraryArgs, json: bool) -> Result<()> {
    let loaded = load_cfg(&args.cfg).ok().map(|l| l.config);
    let mut extra_envs: Vec<String> = Vec::new();
    if let LibraryCmd::Remote(RemoteArgs {
        cmd: RemoteCmd::Add {
            auth_env: Some(env_name),
            ..
        },
    }) = &args.cmd
    {
        extra_envs.push(env_name.clone());
    }
    if let Some(ref cfg) = loaded {
        for r in &cfg.library.repo_remotes {
            if let Some(ref env_name) = r.auth_env {
                extra_envs.push(env_name.clone());
            }
        }
    }
    let resolved_lib_path = resolve_library_path(args.library.as_deref(), loaded.as_ref());
    if let Ok(envs) = LibraryStore::read_repo_remote_auth_envs(&resolved_lib_path) {
        extra_envs.extend(envs);
    }
    let redactor = build_catalog_redactor_with_extra(loaded.as_ref(), &extra_envs);
    let res = run_library(args, loaded, json);
    res.map_err(|e| {
        anyhow!(
            "{}",
            redact_uri_credentials(&redactor.scrub(&format!("{e:#}")))
        )
    })
}

fn resolve_single_or_all(
    lib: &LibraryStore,
    name: Option<&str>,
    all: bool,
) -> Result<Option<String>> {
    if all {
        return Ok(None);
    }
    if let Some(n) = name {
        return Ok(Some(n.trim().to_owned()));
    }
    let remotes = lib.list_repo_remotes()?;
    match remotes.len() {
        0 => bail!("no remotes configured in library (use `mud lib remote add`)"),
        1 => Ok(Some(remotes[0].remote.name.clone())),
        n => bail!("library has {n} remotes; specify a remote name or pass --all"),
    }
}

fn run_library(
    args: LibraryArgs,
    loaded_cfg: Option<mudroom_core::MudroomConfig>,
    json: bool,
) -> Result<()> {
    let cfg = match loaded_cfg {
        Some(c) => c,
        None => load_cfg(&args.cfg)?.config,
    };

    match args.cmd {
        LibraryCmd::Init(a) => {
            let target =
                resolve_library_path(a.path.as_deref().or(args.library.as_deref()), Some(&cfg));
            let actor_id = a
                .actor
                .as_deref()
                .or(cfg.library.actor_id.as_deref())
                .map(ActorId::parse)
                .transpose()?;
            let lib = LibraryStore::init(
                &target,
                LibraryInitOptions {
                    catalog_id: a.catalog_id,
                    library_id: None,
                    actor_id,
                    force: a.force,
                },
            )?;
            emit_library_status(
                &lib,
                &StatusArgs {
                    offline: true,
                    ..Default::default()
                },
                &cfg,
                json,
                "initialized library",
            )
        }
        LibraryCmd::Status(a) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target).with_context(|| {
                format!(
                    "open library '{}' (run `mud lib init` first)",
                    target.display()
                )
            })?;
            emit_library_status(&lib, &a, &cfg, json, "library status")
        }
        LibraryCmd::Open(a) => {
            let target =
                resolve_library_path(a.path.as_deref().or(args.library.as_deref()), Some(&cfg));
            let lib = if target.is_file() {
                LibraryStore::open(&target)?
            } else {
                let actor_id = a
                    .actor
                    .as_deref()
                    .or(cfg.library.actor_id.as_deref())
                    .map(ActorId::parse)
                    .transpose()?;
                LibraryStore::init(
                    &target,
                    LibraryInitOptions {
                        catalog_id: a.catalog_id,
                        library_id: None,
                        actor_id,
                        force: false,
                    },
                )?
            };
            emit_library_status(
                &lib,
                &StatusArgs {
                    offline: true,
                    ..Default::default()
                },
                &cfg,
                json,
                "opened library",
            )
        }
        LibraryCmd::Remote(r) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target)?;
            match r.cmd {
                RemoteCmd::Add {
                    name,
                    uri,
                    catalog_id,
                    role,
                    auth_env,
                    auto_sync,
                    priority,
                } => {
                    let (kind, redacted_uri) = normalize_remote_uri(&uri)?;
                    let cat_id = match catalog_id {
                        Some(id) => id,
                        None => lib.catalog_id()?,
                    };
                    let remote = RepoRemote {
                        name,
                        catalog_id: cat_id,
                        kind,
                        redacted_uri,
                        auth_env,
                        role: role.into(),
                        auto_sync,
                        priority,
                    };
                    lib.upsert_repo_remote(&remote)?;
                    emit(json, &remote, || {
                        let t = Theme::stdout();
                        println!(
                            "{}",
                            t.ok_line(&format!(
                                "registered remote '{}' ({:?}) -> {}",
                                remote.name, remote.kind, remote.redacted_uri
                            ))
                        );
                    })
                }
                RemoteCmd::List => {
                    let rep = RemoteListReport {
                        library_id: lib.library_id()?,
                        remotes: lib.list_repo_remotes()?,
                    };
                    emit(json, &rep, || {
                        println!(
                            "library remotes (library_id={}): {}",
                            rep.library_id,
                            rep.remotes.len()
                        );
                        for rec in &rep.remotes {
                            println!(
                                "  {} [{}] {} (auto_sync={}, priority={})",
                                rec.remote.name,
                                rec.remote.role.as_str(),
                                rec.remote.redacted_uri,
                                rec.remote.auto_sync,
                                rec.remote.priority
                            );
                        }
                    })
                }
                RemoteCmd::Remove { name } => {
                    let removed = lib.remove_repo_remote(&name)?;
                    let rep = RemoteRemoveReport { name, removed };
                    emit(json, &rep, || {
                        println!("remote '{}' removed={}", rep.name, rep.removed);
                    })
                }
            }
        }
        LibraryCmd::Clone(a) => {
            let sp = Spinner::start_if(!json, "Cloning remote library...");
            let dest =
                resolve_library_path(a.dest.as_deref().or(args.library.as_deref()), Some(&cfg));
            let actor = a
                .actor
                .as_deref()
                .or(cfg.library.actor_id.as_deref())
                .map(ActorId::parse)
                .transpose()?;
            let (_kind, redacted_uri) = normalize_remote_uri(&a.uri)?;
            let (_lib, rep) = clone_from_remote(
                &redacted_uri,
                &dest,
                LibraryInitOptions {
                    catalog_id: a.catalog_id,
                    library_id: None,
                    actor_id: actor,
                    force: a.force,
                },
                &a.remote_name,
                &cfg,
            )?;
            sp.finish_clear();
            emit(json, &rep, || {
                let t = Theme::stdout();
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "cloned '{}' -> '{}' (local={}, catalog_id={}, pulled={}, assets={})",
                        rep.redacted_uri,
                        dest.display(),
                        local_sqlite_path_for(&dest).display(),
                        rep.catalog_id,
                        rep.pulled_events,
                        rep.local_assets,
                    ))
                );
            })
        }
        LibraryCmd::Push(a) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target)?;
            let remote_opt = resolve_single_or_all(&lib, a.name.as_deref(), a.all)?;
            let reports = lib.mirror(remote_opt.as_deref(), MirrorDirection::Push, &cfg)?;
            emit_sync_reports(json, &reports, "push")
        }
        LibraryCmd::Pull(a) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = if a.rebuild && !target.is_file() && local_sqlite_path_for(&target).is_file()
            {
                LibraryStore::open(&target)?
            } else {
                LibraryStore::open_existing(&target)?
            };
            let remote_opt = resolve_single_or_all(&lib, a.name.as_deref(), a.all)?;
            if a.rebuild {
                let remotes = lib.list_repo_remotes()?;
                let selected: Vec<_> = match remote_opt.as_deref() {
                    Some(want) => remotes
                        .into_iter()
                        .filter(|r| r.remote.name == want)
                        .collect(),
                    None => remotes,
                };
                if selected.is_empty() {
                    bail!("matching remote not found in library");
                }
                for rec in &selected {
                    let is_sqlite_peer = rec.remote.kind == RepoBackendKind::SqliteReplica
                        || rec.remote.redacted_uri.ends_with(".sqlite")
                        || rec.remote.redacted_uri.ends_with(".db");
                    if is_sqlite_peer {
                        bail!(
                            "--rebuild requires an op-file remote, not SqliteReplica '{}'",
                            rec.remote.name
                        );
                    }
                }
                let mut reports = Vec::with_capacity(selected.len());
                for (idx, rec) in selected.into_iter().enumerate() {
                    reports.push(pull_from_remote(&lib, &rec.remote, &cfg, idx == 0)?);
                }
                emit(json, &reports, || {
                    let t = Theme::stdout();
                    for r in &reports {
                        println!(
                            "{}",
                            t.ok_line(&format!(
                                "pull --rebuild '{}' ({}) pulled={} assets={}",
                                r.remote_name, r.redacted_uri, r.pulled_events, r.local_assets
                            ))
                        );
                    }
                })
            } else {
                let reports = lib.mirror(remote_opt.as_deref(), MirrorDirection::Pull, &cfg)?;
                emit_sync_reports(json, &reports, "pull")
            }
        }
        LibraryCmd::Sync(a) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target)?;
            let remote_opt = resolve_single_or_all(&lib, a.name.as_deref(), a.all)?;
            let reports = lib.mirror(remote_opt.as_deref(), MirrorDirection::Sync, &cfg)?;
            emit_sync_reports(json, &reports, "sync")
        }
        LibraryCmd::Gc(a) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target)?;
            let remotes = lib.list_repo_remotes()?;
            let remote = match a.remote.as_deref() {
                Some(name) => {
                    let found = remotes
                        .into_iter()
                        .find(|r| r.remote.name == name.trim())
                        .ok_or_else(|| anyhow!("library remote '{}' not found", name.trim()))?;
                    Some(found.remote)
                }
                None if remotes.len() == 1 => Some(remotes[0].remote.clone()),
                None => None,
            };
            let grace_ms = i64::try_from(a.grace_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
            let rep = gc_store(&lib, remote.as_ref(), grace_ms, &cfg)?;
            emit(json, &rep, || {
                let t = Theme::stdout();
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "gc checkpoint_prefix={:?} shards={} assets={} remote_ops_pruned={} local_events_pruned={} local_cache_pruned={}",
                        rep.checkpoint_prefix,
                        rep.shards_written,
                        rep.assets_checkpointed,
                        rep.remote_ops_pruned,
                        rep.local_events_pruned,
                        rep.local_cache_pruned,
                    ))
                );
            })
        }
        LibraryCmd::Migrate(m) => cmd_migrate(args.library.as_deref(), m, &cfg, json),
        LibraryCmd::Merge(m) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = if let Some(ref out) = m.out
                && out != &target
            {
                if out.is_file() {
                    LibraryStore::open(out)?
                } else {
                    let base = LibraryStore::open_existing(&target)?;
                    if !m.dry_run {
                        base.migrate(&LibraryMigrateOptions {
                            target: MigrateTarget::Sqlite(out.clone()),
                            rebind_prefixes: Vec::new(),
                            verify: false,
                            force: false,
                            dry_run: false,
                        })?;
                        LibraryStore::open_existing(out)?
                    } else {
                        base
                    }
                }
            } else {
                LibraryStore::open_existing(&target)?
            };
            let opts = LibraryMergeOptions {
                policy: m.edit_conflict.into(),
                merge_collections_by_name: m.merge_collections_by_name,
                dry_run: m.dry_run,
            };
            let rep = lib.merge_from_paths(&m.others, &opts)?;
            emit(json, &rep, || {
                let t = Theme::stdout();
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "merged assets {} -> {} collections={} variants={} virtual_copies_preserved={} dry_run={}",
                        rep.assets_before,
                        rep.assets_after,
                        rep.collections_after,
                        rep.variants_after,
                        rep.virtual_copies_preserved,
                        rep.dry_run
                    ))
                );
            })
        }
        LibraryCmd::Split(s) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target)?;
            let actor = s.actor.as_deref().map(ActorId::parse).transpose()?;
            let rep = lib.split_to(
                &s.out,
                &LibrarySplitOptions {
                    query: s.query,
                    mode: s.mode.into(),
                    new_actor_id: actor,
                    prune_source: s.prune_source,
                    force: s.force,
                    dry_run: s.dry_run,
                },
            )?;
            emit(json, &rep, || {
                let t = Theme::stdout();
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "split {:?} '{}' assets={} collections={} variants={} actor={} dry_run={}",
                        rep.mode,
                        rep.target_path.display(),
                        rep.matched_assets,
                        rep.collections_included,
                        rep.variants_included,
                        rep.target_actor_id,
                        rep.dry_run
                    ))
                );
            })
        }
    }
}

fn emit_library_status(
    lib: &LibraryStore,
    a: &StatusArgs,
    cfg: &mudroom_core::MudroomConfig,
    json: bool,
    label: &str,
) -> Result<()> {
    let st = lib.status()?;
    let pending = lib.pending_local_events_count()?;
    let remotes = if a.offline {
        Vec::new()
    } else {
        lib.repo_sync_status(a.remote.as_deref(), cfg)?
    };
    let payload = LibraryStatusReport {
        library: st,
        local_sqlite_path: lib.local_path().map(Path::to_path_buf),
        pending_local_events: pending,
        remotes,
    };
    emit(json, &payload, || {
        let t = Theme::stdout();
        let path_str = payload
            .library
            .path
            .as_deref()
            .map_or_else(|| "<in-memory>".to_owned(), |p| p.display().to_string());
        println!(
            "{}",
            t.ok_line(&format!(
                "{label} '{}' (id={}, catalog_id={}, actor={}, assets={}, locations={}, index={}, watchers={}, remotes={}, pending={}, collections={}, variants={})",
                path_str,
                payload.library.library_id,
                payload.library.catalog_id,
                payload.library.actor_id,
                payload.library.assets,
                payload.library.locations_registered,
                payload.library.location_index_entries,
                payload.library.watchers,
                payload.library.repo_remotes,
                payload.pending_local_events,
                payload.library.collections,
                payload.library.variants
            ))
        );
        for rem in &payload.remotes {
            println!(
                "  remote {} [{}]: {} ahead={} behind={} health={:?}",
                rem.remote_name,
                rem.role.as_str(),
                rem.redacted_uri,
                rem.ahead_events,
                rem.behind_events,
                rem.health,
            );
        }
    })
}

fn emit_sync_reports(json: bool, reports: &[MirrorSyncReport], verb: &str) -> Result<()> {
    let list = reports.to_vec();
    emit(json, &list, || {
        let t = Theme::stdout();
        for r in reports {
            println!(
                "{}",
                t.ok_line(&format!(
                    "{verb} '{}' ({}) pushed={} pulled={} assets={} converged={}",
                    r.remote_name,
                    r.redacted_uri,
                    r.pushed_events,
                    r.pulled_events,
                    r.local_assets,
                    r.converged
                ))
            );
        }
    })
}

pub(crate) fn normalize_remote_uri(raw: &str) -> Result<(RepoBackendKind, String)> {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        let kind = if trimmed.ends_with(".sqlite") || trimmed.ends_with(".db") {
            RepoBackendKind::SqliteReplica
        } else {
            RepoBackendKind::TransportBundle
        };
        return Ok((kind, redact_uri_credentials(trimmed)));
    }
    let p = Path::new(trimmed);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()?.join(p)
    };
    let kind = if abs.extension().is_some_and(|e| e == "sqlite" || e == "db") || abs.is_file() {
        RepoBackendKind::SqliteReplica
    } else {
        RepoBackendKind::TransportBundle
    };
    Ok((kind, format!("file://{}", abs.display())))
}

fn parse_rebind_pair(raw: &str) -> Result<(String, String)> {
    let (from, to) = raw
        .split_once('=')
        .ok_or_else(|| anyhow!("--rebind-prefix requires <FROM>=<TO>, got '{raw}'"))?;
    if from.trim().is_empty() || to.trim().is_empty() {
        bail!("--rebind-prefix requires non-empty <FROM>=<TO>, got '{raw}'");
    }
    Ok((from.trim().to_owned(), to.trim().to_owned()))
}

fn cmd_migrate(
    cli_lib: Option<&Path>,
    m: MigrateArgs,
    cfg: &mudroom_core::MudroomConfig,
    json: bool,
) -> Result<()> {
    let rebind_prefixes = m
        .rebind_prefixes
        .iter()
        .map(|s| parse_rebind_pair(s))
        .collect::<Result<Vec<_>>>()?;

    let src_path = resolve_library_path(cli_lib, Some(cfg));
    let lib = LibraryStore::open_existing(&src_path)?;
    let to = m.to.unwrap_or(if !rebind_prefixes.is_empty() {
        MigrateToArg::InPlace
    } else {
        MigrateToArg::Sqlite
    });
    let target = match to {
        MigrateToArg::InPlace => MigrateTarget::InPlace,
        MigrateToArg::Sqlite => {
            let p = m
                .target
                .as_deref()
                .ok_or_else(|| anyhow!("--target <PATH> is required with --to sqlite"))?;
            MigrateTarget::Sqlite(PathBuf::from(p))
        }
    };

    let rep = lib.migrate(&LibraryMigrateOptions {
        target,
        rebind_prefixes,
        verify: m.verify,
        force: m.force,
        dry_run: m.dry_run,
    })?;
    emit_migrate_report(&rep, json)
}

fn emit_migrate_report(rep: &mudroom_catalog::LibraryMigrateReport, json: bool) -> Result<()> {
    emit(json, rep, || {
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
                "migrated target='{}' assets={} collections={} variants={} rebound(assets={}, locs={}, reg={}) events={} dry_run={}",
                rep.target,
                rep.assets_migrated,
                rep.collections_migrated,
                rep.variants_migrated,
                rep.assets_rebound,
                rep.locations_rebound,
                rep.registry_rebound,
                rep.events_emitted,
                rep.dry_run
            ))
        );
    })
}
