//! Staged proposal inspection & review CLI (`mud proposal {list, diff, accept, discard}`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::proposal::{ProposalConflictOverride, TargetRegisterKey};
use mudroom_catalog::{LibraryStore, ProposalId, resolve_library_path};

use crate::config::load_cfg;
use crate::edit::ConflictPolicyArg;
use crate::emit;

const PROPOSAL_EXAMPLES: &str = "\
Examples:
  mud proposal list --status staged
  mud proposal diff prop_1234
  mud proposal accept prop_1234 --on-conflict abort
  mud proposal discard prop_1234";

#[derive(Args)]
#[command(after_help = PROPOSAL_EXAMPLES)]
pub(crate) struct ProposalArgs {
    /// Target SQLite Library (.sqlite/.db) (defaults to local SQLite Library).
    #[arg(
        long = "library",
        visible_alias = "lib",
        alias = "catalog",
        global = true,
        value_name = "PATH"
    )]
    pub library: Option<PathBuf>,
    #[command(subcommand)]
    pub cmd: ProposalCmd,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum ProposalStatusArg {
    Staged,
    Applied,
    Discarded,
    Reverted,
}

impl ProposalStatusArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Applied => "applied",
            Self::Discarded => "discarded",
            Self::Reverted => "reverted",
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum ProposalCmd {
    /// List staged/applied/discarded/reverted proposals in local.sqlite.
    List {
        /// Filter by proposal status.
        #[arg(long, value_enum)]
        status: Option<ProposalStatusArg>,
    },
    /// Compute live register-level diff & CAS conflicts for a proposal.
    Diff {
        /// Proposal ID.
        proposal_id: String,
    },
    /// Atomically accept a staged proposal into the library catalog.
    Accept {
        /// Proposal ID.
        proposal_id: String,
        /// Conflict resolution policy when live catalog registers diverged.
        #[arg(long, value_enum, default_value = "abort")]
        on_conflict: ConflictPolicyArg,
        /// Per-register overrides (`<register_key>=keep_mine|take_proposal`).
        #[arg(long = "override", value_name = "KEY=ACTION")]
        overrides: Vec<String>,
    },
    /// Discard a staged proposal without mutating the library catalog.
    Discard {
        /// Proposal ID.
        proposal_id: String,
    },
}

fn open_library(path_opt: Option<&PathBuf>) -> Result<LibraryStore> {
    let cfg = load_cfg(&crate::config::ConfigArgs::default())?.config;
    let mut path = match path_opt {
        Some(p) => p.clone(),
        None => resolve_library_path(None, Some(&cfg)),
    };
    if path.is_dir() {
        path = path.join("library.sqlite");
    }
    LibraryStore::open_existing(&path)
        .with_context(|| format!("open SQLite library {}", path.display()))
}

fn parse_cli_overrides(
    raw: &[String],
) -> Result<BTreeMap<TargetRegisterKey, ProposalConflictOverride>> {
    let mut out = BTreeMap::new();
    for item in raw {
        let Some((k, v)) = item.split_once('=') else {
            bail!("invalid --override '{item}' (expected <register_key>=keep_mine|take_proposal)");
        };
        let tk = TargetRegisterKey::parse(k.trim())
            .with_context(|| format!("invalid register key in --override '{item}'"))?;
        let act = match v.trim().to_ascii_lowercase().as_str() {
            "keep_mine" | "keep-mine" => ProposalConflictOverride::KeepMine,
            "take_proposal" | "take-proposal" => ProposalConflictOverride::TakeProposal,
            other => bail!("invalid override action '{other}' (expected keep_mine|take_proposal)"),
        };
        out.insert(tk, act);
    }
    Ok(out)
}

pub(crate) fn cmd_proposal(args: ProposalArgs, json: bool) -> Result<()> {
    let lib = open_library(args.library.as_ref())?;
    match args.cmd {
        ProposalCmd::List { status } => {
            let list = lib.list_proposals(status.map(ProposalStatusArg::as_str))?;
            let summaries: Vec<serde_json::Value> = list
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "proposal_id": p.proposal_id.as_str(),
                        "title": p.title,
                        "status": p.status.status_kind(),
                        "op_count": p.ops.len(),
                        "created_at_ms": p.created_wall_ms,
                    })
                })
                .collect();
            emit(json, &serde_json::json!({ "proposals": summaries }), || {
                if list.is_empty() {
                    println!("No proposals found.");
                } else {
                    for p in &list {
                        println!(
                            "{}\t{}\t{}\tops={}",
                            p.proposal_id,
                            p.status.status_kind(),
                            p.title,
                            p.ops.len()
                        );
                    }
                }
            })
        }
        ProposalCmd::Diff { proposal_id } => {
            let pid = ProposalId::parse(proposal_id.trim())?;
            let diff = lib.diff_proposal(&pid)?;
            emit(json, &diff, || {
                println!(
                    "proposal={} title={:?} ops={} conflicts={}",
                    diff.proposal_id, diff.title, diff.counts.total_ops, diff.counts.conflicts
                );
                for entry in &diff.entries {
                    let marker = if entry.conflict.is_some() {
                        "CONFLICT"
                    } else if entry.stale_target {
                        "STALE"
                    } else {
                        "OK"
                    };
                    println!(
                        "  [{marker}] {} ({}): {} -> {}",
                        entry.target_key, entry.op_kind, entry.before, entry.after
                    );
                }
            })
        }
        ProposalCmd::Accept {
            proposal_id,
            on_conflict,
            overrides,
        } => {
            let pid = ProposalId::parse(proposal_id.trim())?;
            let ov = parse_cli_overrides(&overrides)?;
            let rep = lib.accept_proposal(&pid, on_conflict.into(), &ov)?;
            emit(json, &rep, || {
                println!(
                    "accepted proposal={} batch={} applied_ops={} skipped={} kept_mine={}",
                    rep.proposal_id,
                    rep.batch_id,
                    rep.applied_ops,
                    rep.skipped_conflicts.len(),
                    rep.kept_mine.len()
                );
            })
        }
        ProposalCmd::Discard { proposal_id } => {
            let pid = ProposalId::parse(proposal_id.trim())?;
            let prop = lib.discard_proposal(&pid)?;
            emit(json, &prop, || {
                println!(
                    "discarded proposal={} title={:?}",
                    prop.proposal_id, prop.title
                );
            })
        }
    }
}
