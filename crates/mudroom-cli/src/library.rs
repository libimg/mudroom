use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::{
    ActorId, EditConflictPolicy, LibraryInitOptions, LibraryMergeOptions, LibraryMigrateOptions,
    LibrarySplitOptions, LibraryStore, MigrateTarget, MirrorDirection, PostgresImportOptions,
    SplitMode, resolve_library_path,
};
use mudroom_core::{
    RepoBackendKind, RepoRemote, RepoRole, is_postgres_uri, redact_uri_credentials,
    strip_uri_credentials, uri_has_inline_password,
};
use serde::Serialize;

use crate::catalog::build_catalog_redactor_with_extra;
use crate::config::{ConfigArgs, load_cfg};
use crate::emit;
use crate::style::Theme;

const LIBRARY_EXAMPLES: &str = "\
Examples:
  mud library init
  mud library status --json
  mud library open ./my-studio.sqlite
  mud library mirror add origin postgres://db.internal/mudroom --auth-env MUDROOM_PG_PW
  mud library mirror sync --all
  mud library migrate --rebind-prefix file:///Volumes/Old=file:///mnt/nas --dry-run
  mud library split --query \"rating:>=3\" --out ./field.sqlite --mode checkout-slice
  mud library merge ./field.sqlite --edit-conflict preserve-virtual-copy";

#[derive(Args)]
#[command(after_help = LIBRARY_EXAMPLES)]
pub(crate) struct LibraryArgs {
    /// Override Library SQLite path (defaults to `MUDROOM_LIBRARY` -> `./.mudroom/library.sqlite` -> `[library].library_path` -> `$XDG_DATA_HOME/mudroom/library.sqlite`).
    #[arg(long, global = true, value_name = "PATH")]
    pub library: Option<PathBuf>,
    #[command(flatten)]
    pub cfg: ConfigArgs,
    #[command(subcommand)]
    pub cmd: LibraryCmd,
}

#[derive(Subcommand)]
pub(crate) enum LibraryCmd {
    /// Initialize a local zero-config SQLite Library (defaults to XDG data dir).
    Init(InitArgs),
    /// Show Library identity, I/O locations/index/watchers/remotes, Catalog, and Edit counts.
    Status,
    /// Open (or auto-create) a local SQLite Library and print its status.
    Open(OpenArgs),
    /// Manage Git-model Library remotes (`add`, `list`, `remove`, `sync`, `push`, `pull`).
    Mirror(MirrorArgs),
    /// Migrate a Library across SQLite, Postgres, Checkout, or rebind storage path prefixes.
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
    /// Device actor ID for CRDT events.
    #[arg(long)]
    actor: Option<String>,
    /// Overwrite an existing Library SQLite file.
    #[arg(long)]
    force: bool,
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
pub(crate) struct MirrorArgs {
    #[command(subcommand)]
    pub cmd: MirrorCmd,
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

#[derive(Subcommand)]
pub(crate) enum MirrorCmd {
    /// Register or update a named Git-model Library remote.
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
    /// List configured Library remotes and sync watermarks.
    List,
    /// Remove a configured Library remote.
    Remove { name: String },
    /// Bidirectionally sync with a named remote (or --all).
    Sync {
        name: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Push local CRDT events to a named remote (or --all).
    Push {
        name: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Pull remote CRDT events from a named remote (or --all).
    Pull {
        name: Option<String>,
        #[arg(long)]
        all: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum MigrateToArg {
    Sqlite,
    Postgres,
    Checkout,
    InPlace,
}

#[derive(Args)]
pub(crate) struct MigrateArgs {
    /// Target backend (`sqlite`, `postgres`, `checkout`, or `in-place`).
    #[arg(long, value_enum)]
    to: Option<MigrateToArg>,
    /// Target file path, checkout directory, or `postgres://` URI.
    #[arg(long)]
    target: Option<String>,
    /// Pull/offboard from an existing Postgres hub into a new SQLite Library.
    #[arg(long)]
    from_postgres: Option<String>,
    /// Logical catalog ID when importing from Postgres.
    #[arg(long)]
    catalog_id: Option<String>,
    /// Env var holding Postgres password.
    #[arg(long)]
    pg_password_env: Option<String>,
    /// Register the Postgres hub as `origin` in `repo_remotes`.
    #[arg(long)]
    bind_origin: bool,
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

pub(crate) fn cmd_library(args: LibraryArgs, json: bool) -> Result<()> {
    let loaded = load_cfg(&args.cfg).ok().map(|l| l.config);
    let pg_env = match &args.cmd {
        LibraryCmd::Migrate(m) => m.pg_password_env.as_deref(),
        LibraryCmd::Mirror(MirrorArgs {
            cmd: MirrorCmd::Add { auth_env, .. },
        }) => auth_env.as_deref(),
        _ => None,
    };
    let mut extra_envs: Vec<String> = Vec::new();
    if let Some(ref cfg) = loaded {
        for r in &cfg.library.repo_remotes {
            if let Some(ref env_name) = r.auth_env {
                extra_envs.push(env_name.clone());
            }
        }
    }
    let resolved_lib_path = resolve_library_path(args.library.as_deref(), loaded.as_ref());
    if resolved_lib_path.is_file()
        && let Ok(lib) = LibraryStore::open_existing(&resolved_lib_path)
        && let Ok(remotes) = lib.list_repo_remotes()
    {
        for rem in remotes {
            if let Some(env_name) = rem.remote.auth_env {
                extra_envs.push(env_name);
            }
        }
    }
    let redactor = build_catalog_redactor_with_extra(loaded.as_ref(), pg_env, None, &extra_envs);
    let res = run_library(args, loaded, json);
    res.map_err(|e| {
        anyhow!(
            "{}",
            redact_uri_credentials(&redactor.scrub(&format!("{e:#}")))
        )
    })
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
            let status = lib.status()?;
            emit_status(json, &status, "initialized library")
        }
        LibraryCmd::Status => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target).with_context(|| {
                format!(
                    "open library '{}' (run `mud library init` first)",
                    target.display()
                )
            })?;
            let status = lib.status()?;
            emit_status(json, &status, "library status")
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
            let status = lib.status()?;
            emit_status(json, &status, "opened library")
        }
        LibraryCmd::Mirror(m) => {
            let target = resolve_library_path(args.library.as_deref(), Some(&cfg));
            let lib = LibraryStore::open_existing(&target)?;
            cmd_mirror(&lib, m, &cfg, json)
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

fn emit_status(json: bool, st: &mudroom_catalog::LibraryStatus, label: &str) -> Result<()> {
    emit(json, st, || {
        let t = Theme::stdout();
        let path_str = st
            .path
            .as_deref()
            .map_or_else(|| "<in-memory>".to_owned(), |p| p.display().to_string());
        println!(
            "{}",
            t.ok_line(&format!(
                "{label} '{}' (id={}, catalog_id={}, actor={}, assets={}, locations={}, index={}, watchers={}, remotes={}, collections={}, variants={})",
                path_str,
                st.library_id,
                st.catalog_id,
                st.actor_id,
                st.assets,
                st.locations_registered,
                st.location_index_entries,
                st.watchers,
                st.repo_remotes,
                st.collections,
                st.variants
            ))
        );
    })
}

fn normalize_remote_uri(raw: &str) -> Result<(RepoBackendKind, String)> {
    let trimmed = raw.trim();
    if is_postgres_uri(trimmed) {
        return Ok((RepoBackendKind::PostgresHub, strip_uri_credentials(trimmed)));
    }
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

#[derive(Serialize)]
struct MirrorListReport {
    library_id: String,
    remotes: Vec<mudroom_catalog::RepoRemoteRecord>,
}

#[derive(Serialize)]
struct MirrorRemoveReport {
    name: String,
    removed: bool,
}

fn cmd_mirror(
    lib: &LibraryStore,
    args: MirrorArgs,
    cfg: &mudroom_core::MudroomConfig,
    json: bool,
) -> Result<()> {
    match args.cmd {
        MirrorCmd::Add {
            name,
            uri,
            catalog_id,
            role,
            auth_env,
            auto_sync,
            priority,
        } => {
            if is_postgres_uri(&uri) && uri_has_inline_password(&uri) && auth_env.is_none() {
                bail!(
                    "Postgres mirror URI contains an inline password; omit the password from the URI and pass --auth-env <ENV_VAR>"
                );
            }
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
        MirrorCmd::List => {
            let rep = MirrorListReport {
                library_id: lib.library_id()?,
                remotes: lib.list_repo_remotes()?,
            };
            emit(json, &rep, || {
                println!(
                    "library remotes (library_id={}): {}",
                    rep.library_id,
                    rep.remotes.len()
                );
                for r in &rep.remotes {
                    println!(
                        "  {} [{}] {} (auto_sync={}, priority={})",
                        r.remote.name,
                        r.remote.role.as_str(),
                        r.remote.redacted_uri,
                        r.remote.auto_sync,
                        r.remote.priority
                    );
                }
            })
        }
        MirrorCmd::Remove { name } => {
            let removed = lib.remove_repo_remote(&name)?;
            let rep = MirrorRemoveReport { name, removed };
            emit(json, &rep, || {
                println!("remote '{}' removed={}", rep.name, rep.removed);
            })
        }
        MirrorCmd::Sync { name, all } => {
            run_mirror_dir(lib, name, all, MirrorDirection::Sync, cfg, json)
        }
        MirrorCmd::Push { name, all } => {
            run_mirror_dir(lib, name, all, MirrorDirection::Push, cfg, json)
        }
        MirrorCmd::Pull { name, all } => {
            run_mirror_dir(lib, name, all, MirrorDirection::Pull, cfg, json)
        }
    }
}

fn run_mirror_dir(
    lib: &LibraryStore,
    name: Option<String>,
    all: bool,
    dir: MirrorDirection,
    cfg: &mudroom_core::MudroomConfig,
    json: bool,
) -> Result<()> {
    let target = if all { None } else { name.as_deref() };
    let reports = lib.mirror(target, dir, cfg)?;
    emit(json, &reports, || {
        let t = Theme::stdout();
        for r in &reports {
            println!(
                "{}",
                t.ok_line(&format!(
                    "mirror {:?} '{}' ({}) pushed={} pulled={} assets(local={}, remote={}) converged={}",
                    r.direction,
                    r.remote_name,
                    r.redacted_uri,
                    r.pushed_events,
                    r.pulled_events,
                    r.local_assets,
                    r.remote_assets,
                    r.converged
                ))
            );
        }
    })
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

    if let Some(ref pg_uri) = m.from_postgres {
        let dst_sqlite = m
            .target
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| resolve_library_path(cli_lib, Some(cfg)));
        let cat_id = m.catalog_id.as_deref().unwrap_or("mudroom");
        let rep = LibraryStore::import_from_postgres(&PostgresImportOptions {
            target_sqlite: &dst_sqlite,
            pg_uri,
            catalog_id: cat_id,
            pg_password_env: m.pg_password_env.as_deref(),
            actor_id: cfg
                .library
                .actor_id
                .as_deref()
                .map(ActorId::parse)
                .transpose()?,
            bind_origin: m.bind_origin,
            force: m.force,
            dry_run: m.dry_run,
        })?;
        return emit_migrate_report(&rep, json);
    }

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
        MigrateToArg::Postgres => {
            let uri = m
                .target
                .as_deref()
                .ok_or_else(|| anyhow!("--target <POSTGRES_URI> is required with --to postgres"))?;
            MigrateTarget::Postgres {
                uri: uri.to_owned(),
                pg_password_env: m.pg_password_env.clone(),
                bind_origin: m.bind_origin,
            }
        }
        MigrateToArg::Checkout => {
            let p = m
                .target
                .as_deref()
                .ok_or_else(|| anyhow!("--target <DIR> is required with --to checkout"))?;
            MigrateTarget::Checkout(PathBuf::from(p))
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
