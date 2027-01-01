//! Self-upgrade (`--release`, `--head`, `--version`, `--check`, `--status`,
//! `--rollback`, `--dry-run`) and install receipt management for the `mud` CLI.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use mudroom_core::{MudroomConfig, NasConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};
use ureq::Agent;
use ureq::config::RedirectAuthHeaders;

use crate::doctor::Redactor;
use crate::emit;
use crate::style::{Spinner, Theme, short_sha};

pub(crate) const DEFAULT_RELEASE_BASE_URL: &str = "https://github.com/libimg/mudroom/releases";
const DEFAULT_GITHUB_API_LATEST_URL: &str =
    "https://api.github.com/repos/libimg/mudroom/releases/latest";
pub(crate) const DEFAULT_GIT_URL: &str = "https://github.com/libimg/mudroom.git";
pub(crate) const ENV_MUDROOM_RELEASE_BASE_URL: &str = "MUDROOM_RELEASE_BASE_URL";
pub(crate) const ENV_MUDROOM_GIT_URL: &str = "MUDROOM_GIT_URL";
const INSTALL_RECEIPT_SCHEMA_VERSION: u32 = 1;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_META_BYTES: usize = 64 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_GLOBAL_TIMEOUT: Duration = Duration::from_secs(120);

#[cfg(windows)]
const BIN_NAME: &str = "mud.exe";
#[cfg(not(windows))]
const BIN_NAME: &str = "mud";

#[cfg(windows)]
const LKG_BACKUP_NAME: &str = ".mud.lkg.exe";
#[cfg(not(windows))]
const LKG_BACKUP_NAME: &str = ".mud.lkg";

const UPGRADE_EXAMPLES: &str = "\
Examples:
  mud upgrade --check
  mud upgrade --release
  mud upgrade --version v0.2.0
  mud upgrade --head
  mud upgrade --status --json
  mud upgrade --rollback
  curl -fsSL https://suo.is/mud | sh";

#[derive(Args, Clone, Debug, Default)]
#[command(after_help = UPGRADE_EXAMPLES)]
pub(crate) struct UpgradeArgs {
    /// Upgrade from GitHub Releases (libimg/mudroom; default when no channel is recorded).
    #[arg(long, conflicts_with = "head")]
    pub release: bool,
    /// Upgrade from source (git clone/fast-forward + cargo build --locked --release -p mudroom-cli).
    #[arg(long, conflicts_with = "release")]
    pub head: bool,
    /// Install a specific release tag (e.g. v0.2.0 or 0.2.0).
    #[arg(
        long,
        value_name = "TAG",
        conflicts_with_all = ["head", "check", "status", "rollback"]
    )]
    pub version: Option<String>,
    /// Check whether an update is available without downloading or building.
    #[arg(long, conflicts_with_all = ["rollback", "status"])]
    pub check: bool,
    /// Show active binary, install receipt (install.json), LKG backup, and source dir.
    #[arg(long, conflicts_with_all = ["check", "rollback"])]
    pub status: bool,
    /// Restore .mud.lkg backup atomically onto the active mud binary.
    #[arg(long, conflicts_with_all = ["check", "status"])]
    pub rollback: bool,
    /// Preview planned upgrade or rollback actions without modifying files.
    #[arg(long)]
    pub dry_run: bool,
    /// Reinstall or rebuild even when already on the target version or commit.
    #[arg(long)]
    pub force: bool,
    /// Override install directory for the mud binary (defaults to current executable dir or ~/.local/bin).
    #[arg(long = "dir", alias = "install-dir", value_name = "PATH")]
    pub dir: Option<PathBuf>,
    /// Override managed git checkout directory for --head (defaults to $XDG_DATA_HOME/mudroom/src).
    #[arg(long = "src-dir", value_name = "PATH")]
    pub src_dir: Option<PathBuf>,
    /// Override GitHub Releases base URL (or $MUDROOM_RELEASE_BASE_URL).
    #[arg(long = "release-base-url", value_name = "URL")]
    pub release_base_url: Option<String>,
    /// Override git remote URL for --head (or $MUDROOM_GIT_URL).
    #[arg(long = "git-url", value_name = "URL")]
    pub git_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstallChannel {
    Release,
    Head,
}

impl InstallChannel {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Head => "head",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct InstallReceipt {
    pub schema_version: u32,
    pub channel: InstallChannel,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub install_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_dir: Option<PathBuf>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
struct UpgradeCheckReport {
    ok: bool,
    channel: InstallChannel,
    available: bool,
    current_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_commit: Option<String>,
    target_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_triple: Option<&'static str>,
    source: String,
}

#[derive(Debug, Clone, Serialize)]
struct UpgradeStatusReport {
    ok: bool,
    current_version: String,
    binary_path: PathBuf,
    binary_exists: bool,
    install_dir: PathBuf,
    lkg_path: PathBuf,
    lkg_exists: bool,
    web_bundle_path: PathBuf,
    web_bundle_exists: bool,
    receipt_path: PathBuf,
    active_channel: InstallChannel,
    src_dir: PathBuf,
    src_exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt: Option<InstallReceipt>,
}

#[derive(Debug, Clone, Serialize)]
struct UpgradeActionReport {
    ok: bool,
    action: &'static str,
    channel: InstallChannel,
    changed: bool,
    dry_run: bool,
    current_version: String,
    target_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    binary_path: PathBuf,
    lkg_path: PathBuf,
    receipt_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    src_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunningWebUiMarker {
    pub pid: u32,
    pub version: String,
    pub url: String,
    pub pwa_dir: PathBuf,
    pub started_at: String,
}

pub(crate) fn cmd_upgrade(args: UpgradeArgs, json: bool) -> Result<()> {
    let redactor = build_upgrade_redactor();
    match run_upgrade(&args, json) {
        Ok(()) => Ok(()),
        Err(err) => Err(anyhow!("{}", redactor.scrub(&format!("{err:#}")))),
    }
}

fn build_upgrade_redactor() -> Redactor {
    let lookup = |k: &str| std::env::var(k).ok();
    Redactor::from_parts(
        &MudroomConfig::default().cloud,
        &NasConfig::default(),
        None,
        &["GITHUB_TOKEN", "GH_TOKEN"],
        &lookup,
    )
}

fn run_upgrade(args: &UpgradeArgs, json: bool) -> Result<()> {
    let install_dir = resolve_install_dir(args.dir.as_deref())?;
    let receipt_path = install_receipt_path()?;
    let receipt = if args.rollback {
        match read_install_receipt(&receipt_path) {
            Ok(r) => r,
            Err(err) => {
                if !json {
                    let t = Theme::stderr();
                    eprintln!(
                        "{}",
                        t.warn_line(&format!(
                            "ignoring unreadable install receipt during rollback: {err}"
                        ))
                    );
                }
                None
            }
        }
    } else {
        read_install_receipt(&receipt_path)?
    };
    let channel = resolve_channel(args, receipt.as_ref());

    if args.status {
        return run_status(
            &install_dir,
            &receipt_path,
            receipt,
            channel,
            args.src_dir.as_deref(),
            json,
        );
    }
    if args.rollback {
        return run_rollback(
            &install_dir,
            &receipt_path,
            receipt.as_ref(),
            args.dry_run,
            json,
        );
    }
    if args.check {
        return match channel {
            InstallChannel::Release => {
                run_check_release(args, &install_dir, receipt.as_ref(), json)
            }
            InstallChannel::Head => run_check_head(args, &install_dir, receipt.as_ref(), json),
        };
    }

    match channel {
        InstallChannel::Release => {
            run_upgrade_release(args, &install_dir, &receipt_path, receipt.as_ref(), json)
        }
        InstallChannel::Head => {
            run_upgrade_head(args, &install_dir, &receipt_path, receipt.as_ref(), json)
        }
    }
}

fn resolve_channel(args: &UpgradeArgs, receipt: Option<&InstallReceipt>) -> InstallChannel {
    if args.release || args.version.is_some() {
        InstallChannel::Release
    } else if args.head {
        InstallChannel::Head
    } else if let Some(r) = receipt {
        r.channel
    } else {
        InstallChannel::Release
    }
}

fn current_version() -> &'static str {
    crate::CLI_VERSION
}

fn probe_installed_binary_version(target_bin: &Path) -> Option<String> {
    if let Ok(exe) = std::env::current_exe()
        && let (Ok(exe_canon), Ok(target_canon)) =
            (fs::canonicalize(exe), fs::canonicalize(target_bin))
        && exe_canon == target_canon
    {
        return Some(current_version().to_owned());
    }
    probe_binary_version(target_bin, false).ok()
}

fn installed_version_for_dir(install_dir: &Path, receipt: Option<&InstallReceipt>) -> String {
    let target_bin = install_dir.join(BIN_NAME);
    if !target_bin.is_file() {
        return "none".to_owned();
    }
    if let Some(probed) = probe_installed_binary_version(&target_bin) {
        return probed;
    }
    if let Some(r) = receipt.filter(|r| r.install_dir == install_dir) {
        return r.version.clone();
    }
    current_version().to_owned()
}

fn current_target_triple() -> Result<&'static str> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => Ok("x86_64-unknown-linux-gnu"),
        ("aarch64", "linux") => Ok("aarch64-unknown-linux-gnu"),
        ("x86_64", "macos") => Ok("x86_64-apple-darwin"),
        ("aarch64", "macos") => Ok("aarch64-apple-darwin"),
        (arch, os) => bail!(
            "unsupported platform `{arch}-{os}` for prebuilt releases (try `mud upgrade --head`)"
        ),
    }
}

pub(crate) fn resolve_mudroom_data_dir() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Ok(p.join("mudroom"));
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join(".local/share/mudroom"));
    }
    if let Some(user_profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(user_profile).join(".local/share/mudroom"));
    }
    bail!("cannot resolve Mudroom data directory (neither XDG_DATA_HOME nor HOME is set)")
}

pub(crate) fn ui_web_marker_path() -> Result<PathBuf> {
    Ok(resolve_mudroom_data_dir()?.join("ui-web.json"))
}

fn install_receipt_path() -> Result<PathBuf> {
    Ok(resolve_mudroom_data_dir()?.join("install.json"))
}

fn default_src_dir(receipt: Option<&InstallReceipt>) -> Result<PathBuf> {
    if let Some(r) = receipt
        && let Some(ref dir) = r.src_dir
    {
        return Ok(dir.clone());
    }
    Ok(resolve_mudroom_data_dir()?.join("src"))
}

fn resolve_install_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        return Ok(parent.to_path_buf());
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join(".local/bin"));
    }
    bail!("cannot determine install directory; pass --dir <PATH>")
}

fn read_install_receipt(path: &Path) -> Result<Option<InstallReceipt>> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let parsed: InstallReceipt = serde_json::from_str(&raw)
                .with_context(|| format!("parse install receipt '{}'", path.display()))?;
            if parsed.schema_version != INSTALL_RECEIPT_SCHEMA_VERSION {
                bail!(
                    "unsupported install receipt schema_version {} in '{}' (expected {})",
                    parsed.schema_version,
                    path.display(),
                    INSTALL_RECEIPT_SCHEMA_VERSION
                );
            }
            Ok(Some(parsed))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read install receipt '{}'", path.display())),
    }
}

fn write_install_receipt(path: &Path, receipt: &InstallReceipt) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("invalid install receipt path '{}'", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create receipt directory '{}'", parent.display()))?;
    let json = serde_json::to_string_pretty(receipt)?;
    let mut tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("create temp receipt in '{}'", parent.display()))?;
    tmp.write_all(json.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("write install receipt '{}'", path.display()))?;
    Ok(())
}

pub(crate) fn now_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn resolve_release_base_url(args: &UpgradeArgs) -> Result<String> {
    let raw = args
        .release_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(ENV_MUDROOM_RELEASE_BASE_URL)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_RELEASE_BASE_URL.to_owned());
    let cleaned = raw.trim_end_matches('/').to_owned();
    validate_http_url(&cleaned, "release base URL")?;
    Ok(cleaned)
}

fn resolve_git_url(args: &UpgradeArgs) -> Result<String> {
    let raw = args
        .git_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(ENV_MUDROOM_GIT_URL)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_GIT_URL.to_owned());
    validate_git_url(&raw)?;
    Ok(raw)
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
}

fn validate_http_url(raw: &str, label: &str) -> Result<()> {
    let parsed = url::Url::parse(raw).with_context(|| format!("invalid {label}: '{raw}'"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("{label} must not embed credentials");
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if parsed.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => bail!("{label} requires https:// (plain http:// is allowed only on loopback)"),
        other => bail!("unsupported {label} scheme '{other}' (expected https://)"),
    }
}

fn validate_git_url(raw: &str) -> Result<()> {
    let parsed = url::Url::parse(raw).with_context(|| format!("invalid git URL: '{raw}'"))?;
    if parsed.password().is_some() || (!parsed.username().is_empty() && parsed.scheme() != "ssh") {
        bail!("git URL must not embed credentials");
    }
    match parsed.scheme() {
        "https" | "ssh" | "file" => Ok(()),
        "http" if parsed.host_str().is_some_and(is_loopback_host) => Ok(()),
        other => bail!("unsupported git URL scheme '{other}'"),
    }
}

fn normalize_release_tag(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("release tag cannot be empty");
    }
    let body = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    if body.is_empty()
        || body.contains("..")
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        bail!("invalid release tag '{trimmed}'");
    }
    Ok(format!("v{body}"))
}

fn versions_match(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches(['v', 'V']) == b.trim().trim_start_matches(['v', 'V'])
}

fn is_github_auth_url(url_str: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url_str) else {
        return false;
    };
    if parsed.scheme() != "https" || parsed.port_or_known_default() != Some(443) {
        return false;
    }
    parsed.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("api.github.com")
    })
}

fn github_token_if_allowed(url_str: &str) -> Option<String> {
    if !is_github_auth_url(url_str) {
        return None;
    }
    for var in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn build_http_agent(max_redirects: u32) -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(max_redirects)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
        .timeout_global(Some(HTTP_GLOBAL_TIMEOUT))
        .build()
        .into()
}

fn http_get_bounded(
    agent: &Agent,
    url: &str,
    label: &str,
    max_bytes: usize,
) -> Result<(u16, Option<String>, Vec<u8>)> {
    validate_http_url(url, label)?;
    let mut req = agent
        .get(url)
        .header("User-Agent", &format!("mud/{}", current_version()));
    if let Some(tok) = github_token_if_allowed(url) {
        req = req.header("Authorization", &format!("Bearer {tok}"));
    }
    let mut resp = req.call().with_context(|| format!("GET {label} ({url})"))?;
    let status = resp.status().as_u16();
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut reader = resp
        .body_mut()
        .as_reader()
        .take((max_bytes as u64).saturating_add(1));
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .with_context(|| format!("read {label} response body"))?;
    if buf.len() > max_bytes {
        bail!("{label} exceeds maximum size of {max_bytes} bytes");
    }
    Ok((status, location, buf))
}

fn resolve_latest_release_tag(base_url: &str, target: &str) -> Result<String> {
    let no_redir = build_http_agent(0);
    let latest_url = format!("{base_url}/latest");
    let (status, location, body) =
        http_get_bounded(&no_redir, &latest_url, "latest release", MAX_META_BYTES)?;
    if (300..400).contains(&status)
        && let Some(loc) = location
    {
        if let Some((_, tag_part)) = loc.rsplit_once("/tag/") {
            let clean = tag_part
                .split(['?', '#'])
                .next()
                .unwrap_or(tag_part)
                .trim_matches('/');
            return normalize_release_tag(clean);
        }
        // Only follow a non-/tag/ redirect (e.g. a vanity alias -> /releases/tag/vX.Y.Z)
        // with bounded redirects instead of guessing from the final path segment.
        let redir_agent = build_http_agent(4);
        if let Ok((200, _, redir_body)) =
            http_get_bounded(&redir_agent, &latest_url, "latest release", MAX_META_BYTES)
        {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&redir_body)
                && let Some(tag) = v.get("tag_name").and_then(|x| x.as_str())
            {
                return normalize_release_tag(tag);
            }
            let text = String::from_utf8_lossy(&redir_body);
            let first_line = text.lines().next().unwrap_or("").trim();
            if !first_line.is_empty()
                && !first_line.starts_with('<')
                && !first_line.starts_with('{')
                && !first_line.starts_with('[')
            {
                return normalize_release_tag(first_line);
            }
        }
    }
    if status == 200 {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body)
            && let Some(tag) = v.get("tag_name").and_then(|x| x.as_str())
        {
            return normalize_release_tag(tag);
        }
        let text = String::from_utf8_lossy(&body);
        let first_line = text.lines().next().unwrap_or("").trim();
        if !first_line.is_empty()
            && !first_line.starts_with('<')
            && !first_line.starts_with('{')
            && !first_line.starts_with('[')
        {
            return normalize_release_tag(first_line);
        }
    }

    if base_url == DEFAULT_RELEASE_BASE_URL {
        let api_agent = build_http_agent(4);
        let (api_status, _, api_body) = http_get_bounded(
            &api_agent,
            DEFAULT_GITHUB_API_LATEST_URL,
            "GitHub API latest release",
            MAX_META_BYTES,
        )?;
        if api_status == 200 {
            let v: serde_json::Value = serde_json::from_slice(&api_body)
                .context("parse GitHub API latest release JSON")?;
            if let Some(tag) = v.get("tag_name").and_then(|x| x.as_str()) {
                return normalize_release_tag(tag);
            }
        }
    }

    let sums_agent = build_http_agent(4);
    let sums_url = format!("{base_url}/latest/download/SHA256SUMS");
    if let Ok((200, _, sums_body)) =
        http_get_bounded(&sums_agent, &sums_url, "latest SHA256SUMS", MAX_META_BYTES)
        && let Ok(tag) = extract_release_tag_from_sha256sums(&sums_body, target)
    {
        return Ok(tag);
    }

    bail!(
        "failed to resolve latest release tag from '{base_url}' (HTTP {status}); try `mud upgrade --head` if no release is published yet"
    )
}

fn extract_release_tag_from_sha256sums(sums: &[u8], target: &str) -> Result<String> {
    let text = std::str::from_utf8(sums).context("SHA256SUMS is not valid UTF-8")?;
    let suffix = format!("-{target}.tar.gz");
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let _hex = parts.next();
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let name = name_raw.trim_start_matches('*');
        if let Some(stem) = name
            .strip_prefix("mud-")
            .and_then(|s| s.strip_suffix(&suffix))
        {
            return normalize_release_tag(stem);
        }
    }
    bail!("no release entry matching 'mud-*-{target}.tar.gz' found in SHA256SUMS")
}

fn parse_sha256_file(raw: &[u8], expected_asset: &str) -> Result<String> {
    let text = std::str::from_utf8(raw).context(".sha256 file is not valid UTF-8")?;
    let mut fallback: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hex_part) = parts.next() else {
            continue;
        };
        if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let hex_lower = hex_part.to_ascii_lowercase();
        match parts.next() {
            Some(file_part) => {
                let clean_name = file_part.trim_start_matches('*');
                let base_name = clean_name.rsplit('/').next().unwrap_or(clean_name);
                if base_name == expected_asset {
                    return Ok(hex_lower);
                }
            }
            None => {
                if fallback.is_none() {
                    fallback = Some(hex_lower);
                }
            }
        }
    }
    fallback.ok_or_else(|| anyhow!("no valid 64-hex SHA-256 digest found for '{expected_asset}'"))
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn download_verified_release_archive(
    base_url: &str,
    tag: &str,
    target: &str,
    stage_dir: &Path,
) -> Result<(PathBuf, String, String)> {
    let asset_name = format!("mud-{tag}-{target}.tar.gz");
    let sha_url = format!("{base_url}/download/{tag}/{asset_name}.sha256");
    let archive_url = format!("{base_url}/download/{tag}/{asset_name}");

    let agent = build_http_agent(5);
    let (sha_status, _, sha_bytes) =
        http_get_bounded(&agent, &sha_url, "release .sha256", MAX_META_BYTES)?;
    if sha_status != 200 {
        bail!("fetching checksum '{sha_url}' returned HTTP {sha_status}");
    }
    let expected_sha = parse_sha256_file(&sha_bytes, &asset_name)?;

    validate_http_url(&archive_url, "release archive URL")?;
    let mut req = agent
        .get(&archive_url)
        .header("User-Agent", &format!("mud/{}", current_version()));
    if let Some(tok) = github_token_if_allowed(&archive_url) {
        req = req.header("Authorization", &format!("Bearer {tok}"));
    }
    let mut resp = req
        .call()
        .with_context(|| format!("GET release archive '{archive_url}'"))?;
    let status = resp.status().as_u16();
    if status != 200 {
        bail!("fetching release archive '{asset_name}' returned HTTP {status}");
    }
    if let Some(cl) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        && cl > MAX_ARCHIVE_BYTES
    {
        bail!("release archive '{asset_name}' exceeds {MAX_ARCHIVE_BYTES} byte limit");
    }

    let archive_path = stage_dir.join(&asset_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&archive_path)
        .with_context(|| format!("create staging archive '{}'", archive_path.display()))?;

    let mut reader = resp.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("stream release archive '{asset_name}'"))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .filter(|&sum| sum <= MAX_ARCHIVE_BYTES)
            .ok_or_else(|| {
                anyhow!("release archive '{asset_name}' exceeds {MAX_ARCHIVE_BYTES} byte limit")
            })?;
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
    }
    if total == 0 {
        bail!("release archive '{asset_name}' is empty");
    }
    file.sync_all()?;
    drop(file);

    let actual_sha = hex_encode_lower(&hasher.finalize());
    if !ct_eq_bytes(actual_sha.as_bytes(), expected_sha.as_bytes()) {
        bail!("SHA-256 mismatch for '{asset_name}': expected {expected_sha}, got {actual_sha}");
    }

    Ok((archive_path, asset_name, actual_sha))
}

fn validate_tar_entries(archive_path: &Path) -> Result<()> {
    let verbose = Command::new("tar")
        .arg("-tvzf")
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .context("run `tar -tvzf` to inspect release archive entry types")?;
    if !verbose.status.success() {
        bail!(
            "failed inspecting release archive entry types: {}",
            String::from_utf8_lossy(&verbose.stderr).trim()
        );
    }
    let verbose_stdout =
        String::from_utf8(verbose.stdout).context("tar listing contains non-UTF-8 entries")?;
    for line in verbose_stdout.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            continue;
        }
        match trimmed.as_bytes().first().copied() {
            Some(b'-' | b'd') => {}
            _ => bail!("unsafe non-regular entry in release archive: '{trimmed}'"),
        }
    }

    let list = Command::new("tar")
        .arg("-tzf")
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .context("run `tar -tzf` to inspect release archive")?;
    if !list.status.success() {
        bail!(
            "failed listing release archive entries: {}",
            String::from_utf8_lossy(&list.stderr).trim()
        );
    }
    let stdout = String::from_utf8(list.stdout).context("tar listing contains non-UTF-8 paths")?;
    let mut count = 0usize;
    for raw_entry in stdout.lines() {
        let entry = raw_entry.trim_end_matches('\r');
        if entry.is_empty() {
            continue;
        }
        count += 1;
        if entry.starts_with('/') || entry.starts_with('\\') || entry.contains('\0') {
            bail!("unsafe absolute path in release archive: '{entry}'");
        }
        for comp in Path::new(entry).components() {
            match comp {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!("path traversal or root component in release archive: '{entry}'");
                }
            }
        }
    }
    if count == 0 {
        bail!("release archive contains no entries");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiBundleKind {
    Web,
    LegacyPwa,
}

impl UiBundleKind {
    const fn dir_name(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::LegacyPwa => "pwa",
        }
    }

    const fn lkg_name(self) -> &'static str {
        match self {
            Self::Web => ".web.lkg",
            Self::LegacyPwa => ".pwa.lkg",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Web => "Web UI",
            Self::LegacyPwa => "PWA",
        }
    }
}

struct ExtractedArchive {
    bin_path: PathBuf,
    ui_bundle: Option<(UiBundleKind, PathBuf)>,
}

fn extract_verified_archive(
    archive_path: &Path,
    stage_dir: &Path,
    tag: &str,
    target: &str,
) -> Result<ExtractedArchive> {
    validate_tar_entries(archive_path)?;
    let extract_dir = stage_dir.join("extract");
    fs::create_dir_all(&extract_dir)?;
    let out = Command::new("tar")
        .args(["-xzf"])
        .arg(archive_path)
        .arg("--no-same-owner")
        .arg("-C")
        .arg(&extract_dir)
        .stdin(Stdio::null())
        .output()
        .context("run `tar -xzf` to extract release archive")?;
    if !out.status.success() {
        bail!(
            "failed extracting release archive: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let extract_canon = fs::canonicalize(&extract_dir)?;
    let pkg_dir = format!("mud-{tag}-{target}");
    let mut candidates = vec![
        (extract_dir.join(BIN_NAME), extract_dir.clone()),
        (extract_dir.join("bin").join(BIN_NAME), extract_dir.clone()),
        (
            extract_dir.join(&pkg_dir).join(BIN_NAME),
            extract_dir.join(&pkg_dir),
        ),
        (
            extract_dir.join(&pkg_dir).join("bin").join(BIN_NAME),
            extract_dir.join(&pkg_dir),
        ),
    ];
    if let Ok(entries) = fs::read_dir(&extract_dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() {
                candidates.push((p.join(BIN_NAME), p.clone()));
                candidates.push((p.join("bin").join(BIN_NAME), p));
            }
        }
    }

    for (cand, root_dir) in candidates {
        let Ok(meta) = fs::symlink_metadata(&cand) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let canon = fs::canonicalize(&cand)?;
        if !canon.starts_with(&extract_canon) {
            bail!(
                "extracted binary escapes staging directory: '{}'",
                cand.display()
            );
        }
        ensure_executable(&canon)?;

        let ui_bundle = find_extracted_ui_bundle(&root_dir, &extract_dir, &extract_canon)?;
        return Ok(ExtractedArchive {
            bin_path: canon,
            ui_bundle,
        });
    }

    bail!("release archive did not contain a valid '{BIN_NAME}' binary")
}

fn find_extracted_ui_bundle(
    root_dir: &Path,
    extract_dir: &Path,
    extract_canon: &Path,
) -> Result<Option<(UiBundleKind, PathBuf)>> {
    let candidates = [
        (UiBundleKind::Web, root_dir.join("share/mudroom/web")),
        (UiBundleKind::Web, extract_dir.join("share/mudroom/web")),
        (UiBundleKind::Web, root_dir.join("web")),
        (UiBundleKind::Web, extract_dir.join("web")),
        (UiBundleKind::LegacyPwa, root_dir.join("share/mudroom/pwa")),
        (
            UiBundleKind::LegacyPwa,
            extract_dir.join("share/mudroom/pwa"),
        ),
        (UiBundleKind::LegacyPwa, root_dir.join("pwa/dist")),
        (UiBundleKind::LegacyPwa, extract_dir.join("pwa/dist")),
    ];
    for (kind, path) in candidates {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            bail!(
                "refusing symlinked {} directory in archive: '{}'",
                kind.label(),
                path.display()
            );
        }
        if !meta.is_dir() {
            bail!(
                "{} bundle path in archive is not a directory: '{}'",
                kind.label(),
                path.display()
            );
        }
        let canon = fs::canonicalize(&path)?;
        if !canon.starts_with(extract_canon) {
            bail!(
                "extracted {} directory escapes staging directory: '{}'",
                kind.label(),
                path.display()
            );
        }
        if !is_valid_ui_bundle(&canon, kind)? {
            bail!(
                "{} bundle directory in archive is incomplete or invalid: '{}'",
                kind.label(),
                path.display()
            );
        }
        return Ok(Some((kind, canon)));
    }
    Ok(None)
}

fn is_valid_ui_bundle(dir: &Path, kind: UiBundleKind) -> Result<bool> {
    let required: [&Path; 2] = match kind {
        UiBundleKind::Web => [Path::new("index.html"), Path::new("src/app.js")],
        UiBundleKind::LegacyPwa => [Path::new("index.html"), Path::new("mudroom_ui_bg.wasm")],
    };
    for rel in required {
        let full = dir.join(rel);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            return Ok(false);
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn ensure_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn verify_candidate_binary(bin_path: &Path) -> Result<String> {
    probe_binary_version(bin_path, true)
}

fn probe_binary_version(bin_path: &Path, make_executable: bool) -> Result<String> {
    let meta = fs::symlink_metadata(bin_path)
        .with_context(|| format!("stat candidate binary '{}'", bin_path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
        bail!(
            "candidate '{}' must be a non-empty regular file",
            bin_path.display()
        );
    }
    if make_executable {
        ensure_executable(bin_path)?;
    }

    let out = Command::new(bin_path)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run canary `{} --version`", bin_path.display()))?;
    if !out.status.success() {
        bail!(
            "candidate `{} --version` failed with status {}",
            bin_path.display(),
            out.status
        );
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let parsed = text
        .split_whitespace()
        .last()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("candidate `--version` produced empty output"))?;
    Ok(parsed)
}

fn atomic_install_binary(candidate: &Path, install_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(install_dir)
        .with_context(|| format!("create install directory '{}'", install_dir.display()))?;

    let target_bin = install_dir.join(BIN_NAME);
    let lkg_bin = install_dir.join(LKG_BACKUP_NAME);
    let staged_bin = stage_executable_in(install_dir, candidate)?;

    if let Ok(meta) = fs::symlink_metadata(&target_bin)
        && !meta.file_type().is_symlink()
        && meta.is_file()
        && meta.len() > 0
    {
        let staged_lkg = stage_executable_in(install_dir, &target_bin)?;
        staged_lkg
            .persist(&lkg_bin)
            .map_err(|e| e.error)
            .with_context(|| format!("save LKG backup '{}'", lkg_bin.display()))?;
    }

    staged_bin
        .persist(&target_bin)
        .map_err(|e| e.error)
        .with_context(|| format!("install binary '{}'", target_bin.display()))?;

    Ok((target_bin, lkg_bin))
}

fn stage_executable_in(dir: &Path, src: &Path) -> Result<NamedTempFile> {
    let mut in_f = File::open(src).with_context(|| format!("open '{}'", src.display()))?;
    let mut tmp = NamedTempFile::new_in(dir)
        .with_context(|| format!("create temp file in '{}'", dir.display()))?;
    std::io::copy(&mut in_f, tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    ensure_executable(tmp.path())?;
    Ok(tmp)
}

fn ui_bundle_paths_for_install_dir(
    install_dir: &Path,
    kind: UiBundleKind,
) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let canon_bin_dir = match fs::canonicalize(install_dir) {
        Ok(p) => p,
        Err(_) => {
            if install_dir.is_absolute() {
                install_dir.to_path_buf()
            } else {
                std::env::current_dir()
                    .context("resolve current directory")?
                    .join(install_dir)
            }
        }
    };
    let share_dir = canon_bin_dir
        .parent()
        .unwrap_or(&canon_bin_dir)
        .join("share/mudroom");
    Ok((
        share_dir.clone(),
        share_dir.join(kind.dir_name()),
        share_dir.join(kind.lkg_name()),
    ))
}

fn copy_dir_regular_files(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("create '{}'", dst.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("read '{}'", src.display()))? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            bail!("refusing symlink inside UI bundle '{}'", path.display());
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_regular_files(&path, &target)?;
        } else if meta.is_file() {
            let mut in_f = File::open(&path)?;
            let mut out_f = File::create(&target)?;
            std::io::copy(&mut in_f, &mut out_f)?;
            out_f.sync_all()?;
        } else {
            bail!(
                "unsupported non-regular entry in UI bundle '{}'",
                path.display()
            );
        }
    }
    Ok(())
}

fn collect_sorted_bundle_files(cur: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(cur)?.collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            bail!("refusing symlink inside UI bundle '{}'", path.display());
        }
        if meta.is_dir() {
            collect_sorted_bundle_files(&path, out)?;
        } else if meta.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn stage_web_bundle_with_cache_hash(src_web: &Path, dst_web: &Path) -> Result<()> {
    copy_dir_regular_files(src_web, dst_web)?;
    let sw_path = dst_web.join("sw.js");
    if !sw_path.is_file() {
        return Ok(());
    }
    let mut files = Vec::new();
    collect_sorted_bundle_files(dst_web, &mut files)?;
    let mut hasher = Sha256::new();
    for fp in files {
        let rel = fp.strip_prefix(dst_web).unwrap_or(&fp);
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        let bytes = fs::read(&fp)?;
        hasher.update(&bytes);
    }
    let digest_hex: String = hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let sw_raw = fs::read_to_string(&sw_path)?;
    let marker = "mudroom-web-shell-";
    if let Some(start) = sw_raw.find(marker) {
        let after = start + marker.len();
        let end = sw_raw[after..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .map_or(sw_raw.len(), |i| after + i);
        let mut updated = String::with_capacity(sw_raw.len() + 16);
        updated.push_str(&sw_raw[..after]);
        updated.push_str(&digest_hex);
        updated.push_str(&sw_raw[end..]);
        fs::write(&sw_path, updated)?;
    }
    Ok(())
}

fn atomic_install_ui_bundle(
    src_bundle: &Path,
    install_dir: &Path,
    kind: UiBundleKind,
) -> Result<PathBuf> {
    if !is_valid_ui_bundle(src_bundle, kind)? {
        bail!(
            "{} bundle directory is invalid or incomplete: '{}'",
            kind.label(),
            src_bundle.display()
        );
    }
    fs::create_dir_all(install_dir)
        .with_context(|| format!("create install directory '{}'", install_dir.display()))?;
    let (share_dir, target_dir, lkg_dir) = ui_bundle_paths_for_install_dir(install_dir, kind)?;
    fs::create_dir_all(&share_dir).with_context(|| {
        format!(
            "create {} share directory '{}'",
            kind.label(),
            share_dir.display()
        )
    })?;
    if let Ok(meta) = fs::symlink_metadata(&target_dir)
        && meta.file_type().is_symlink()
    {
        bail!(
            "refusing to overwrite symlinked {} directory '{}'",
            kind.label(),
            target_dir.display()
        );
    }

    let staged = tempfile::Builder::new()
        .prefix(&format!(".{}.tmp.", kind.dir_name()))
        .tempdir_in(&share_dir)
        .with_context(|| {
            format!(
                "create staged {} dir in '{}'",
                kind.label(),
                share_dir.display()
            )
        })?;
    let staged_root = staged.path().join(kind.dir_name());
    copy_dir_regular_files(src_bundle, &staged_root)?;

    let old_lkg = tempfile::Builder::new()
        .prefix(&format!(".{}.old_lkg.", kind.dir_name()))
        .tempdir_in(&share_dir)
        .with_context(|| {
            format!(
                "create {} backup dir in '{}'",
                kind.label(),
                share_dir.display()
            )
        })?;
    let old_lkg_saved = old_lkg.path().join(kind.dir_name());
    let had_lkg = fs::symlink_metadata(&lkg_dir).is_ok();
    if had_lkg {
        fs::rename(&lkg_dir, &old_lkg_saved).with_context(|| {
            format!(
                "rotate previous {} LKG '{}'",
                kind.label(),
                lkg_dir.display()
            )
        })?;
    }

    let had_target = fs::symlink_metadata(&target_dir).is_ok();
    if had_target && let Err(err) = fs::rename(&target_dir, &lkg_dir) {
        if had_lkg {
            let _ = fs::rename(&old_lkg_saved, &lkg_dir);
        }
        return Err(err)
            .with_context(|| format!("backup {} dir '{}'", kind.label(), target_dir.display()));
    }

    if let Err(err) = fs::rename(&staged_root, &target_dir) {
        if had_target {
            let _ = fs::rename(&lkg_dir, &target_dir);
        }
        if had_lkg {
            let _ = fs::rename(&old_lkg_saved, &lkg_dir);
        }
        return Err(err)
            .with_context(|| format!("install {} dir '{}'", kind.label(), target_dir.display()));
    }

    if kind == UiBundleKind::Web {
        let legacy_pwa = share_dir.join(UiBundleKind::LegacyPwa.dir_name());
        let legacy_lkg = share_dir.join(UiBundleKind::LegacyPwa.lkg_name());
        if let Ok(meta) = fs::symlink_metadata(&legacy_pwa)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
        {
            let _ = fs::remove_dir_all(&legacy_lkg);
            let _ = fs::rename(&legacy_pwa, &legacy_lkg);
        } else {
            let _ = fs::remove_dir_all(&legacy_lkg);
        }
    }

    Ok(target_dir)
}

fn has_installed_web_bundle(install_dir: &Path) -> bool {
    let Ok((_share, target_dir, _lkg)) =
        ui_bundle_paths_for_install_dir(install_dir, UiBundleKind::Web)
    else {
        return false;
    };
    let Ok(meta) = fs::symlink_metadata(&target_dir) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.is_dir()
        && is_valid_ui_bundle(&target_dir, UiBundleKind::Web).unwrap_or(false)
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        if !proc_dir.exists() {
            return false;
        }
        let Ok(cmdline) = fs::read(proc_dir.join("cmdline")) else {
            return false;
        };
        if cmdline.is_empty() {
            return false;
        }
        let text = String::from_utf8_lossy(&cmdline);
        text.contains(BIN_NAME) || text.contains("mudroom")
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn detect_running_web_ui_warning() -> Option<String> {
    let marker_path = ui_web_marker_path().ok()?;
    let raw = fs::read_to_string(&marker_path).ok()?;
    let Ok(marker) = serde_json::from_str::<RunningWebUiMarker>(&raw) else {
        let _ = fs::remove_file(&marker_path);
        return None;
    };
    if !pid_is_alive(marker.pid) {
        let _ = fs::remove_file(&marker_path);
        return None;
    }
    Some(format!(
        "mud ui --web is currently running (pid {}, version {}, {}) — restart it to serve the updated UI and APIs",
        marker.pid, marker.version, marker.url
    ))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn detect_path_shadow_warning(install_dir: &Path) -> Option<String> {
    let target_bin = install_dir.join(BIN_NAME);
    let target_canon = fs::canonicalize(&target_bin).ok()?;
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let cand = dir.join(BIN_NAME);
        if !is_executable_file(&cand) {
            continue;
        }
        let Ok(cand_canon) = fs::canonicalize(&cand) else {
            continue;
        };
        if cand_canon == target_canon {
            return None;
        }
        return Some(format!(
            "another `{BIN_NAME}` binary at '{}' precedes '{}' in PATH",
            cand.display(),
            target_bin.display()
        ));
    }
    None
}

fn collect_upgrade_warnings(install_dir: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(w) = detect_running_web_ui_warning() {
        warnings.push(w);
    }
    if let Some(w) = detect_path_shadow_warning(install_dir) {
        warnings.push(w);
    }
    warnings
}

fn print_upgrade_warnings_human(warnings: &[String]) {
    let t = Theme::stderr();
    for w in warnings {
        eprintln!("{}", t.warn_line(w));
    }
}

fn rollback_ui_bundle_kind(install_dir: &Path, kind: UiBundleKind) -> Result<()> {
    let (share_dir, target_dir, lkg_dir) = ui_bundle_paths_for_install_dir(install_dir, kind)?;
    let Ok(meta) = fs::symlink_metadata(&lkg_dir) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() || !meta.is_dir() || !is_valid_ui_bundle(&lkg_dir, kind)? {
        return Ok(());
    }
    if let Ok(target_meta) = fs::symlink_metadata(&target_dir)
        && target_meta.file_type().is_symlink()
    {
        bail!(
            "refusing to overwrite symlinked {} directory '{}'",
            kind.label(),
            target_dir.display()
        );
    }
    let staged = tempfile::Builder::new()
        .prefix(&format!(".{}.rb.", kind.dir_name()))
        .tempdir_in(&share_dir)
        .with_context(|| {
            format!(
                "create {} rollback dir in '{}'",
                kind.label(),
                share_dir.display()
            )
        })?;
    let staged_root = staged.path().join(kind.dir_name());
    copy_dir_regular_files(&lkg_dir, &staged_root)?;

    let old_target = staged.path().join("prev_bundle");
    let had_target = fs::symlink_metadata(&target_dir).is_ok();
    if had_target {
        fs::rename(&target_dir, &old_target).with_context(|| {
            format!(
                "stage existing {} dir '{}'",
                kind.label(),
                target_dir.display()
            )
        })?;
    }
    if let Err(err) = fs::rename(&staged_root, &target_dir) {
        if had_target {
            let _ = fs::rename(&old_target, &target_dir);
        }
        return Err(err).with_context(|| {
            format!(
                "restore {} dir '{}' from LKG",
                kind.label(),
                target_dir.display()
            )
        });
    }
    Ok(())
}

fn rollback_ui_bundles(install_dir: &Path) -> Result<()> {
    rollback_ui_bundle_kind(install_dir, UiBundleKind::Web)?;
    rollback_ui_bundle_kind(install_dir, UiBundleKind::LegacyPwa)?;
    Ok(())
}

fn rollback_binary_after_bundle_failure(
    had_prior_bin: bool,
    installed_bin: &Path,
    lkg_bin: &Path,
    install_dir: &Path,
) {
    if had_prior_bin {
        if let Ok(meta) = fs::symlink_metadata(lkg_bin)
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && meta.len() > 0
            && let Ok(staged) = stage_executable_in(install_dir, lkg_bin)
        {
            let _ = staged.persist(installed_bin);
        }
    } else {
        let _ = fs::remove_file(installed_bin);
    }
}

fn has_wasm_pwa_toolchain() -> bool {
    let wb_ok = Command::new("wasm-bindgen")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !wb_ok {
        return false;
    }
    Command::new("rustup")
        .args(["target", "list", "--installed"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| l.trim() == "wasm32-unknown-unknown")
        })
}

fn install_head_ui_bundle(src_dir: &Path, install_dir: &Path, json: bool) -> Result<()> {
    let web_src = src_dir.join("web");
    if let Ok(meta) = fs::symlink_metadata(&web_src)
        && meta.file_type().is_symlink()
    {
        bail!(
            "refusing symlinked web UI directory '{}'",
            web_src.display()
        );
    }
    if web_src.is_dir() && is_valid_ui_bundle(&web_src, UiBundleKind::Web)? {
        let tmp_web = TempDir::new().context("create temp web UI staging dir")?;
        let staged_web = tmp_web.path().join("web");
        stage_web_bundle_with_cache_hash(&web_src, &staged_web)?;
        atomic_install_ui_bundle(&staged_web, install_dir, UiBundleKind::Web)?;
        return Ok(());
    }

    let dist_cand = src_dir.join("crates/mudroom-ui/pwa/dist");
    let build_script = src_dir.join("crates/mudroom-ui/pwa/build-wasm.sh");
    if build_script.is_file() && has_wasm_pwa_toolchain() {
        let tmp_pwa = TempDir::new().context("create temp PWA build dir")?;
        let build_out = Command::new("bash")
            .arg(&build_script)
            .arg(tmp_pwa.path())
            .current_dir(src_dir)
            .stdin(Stdio::null())
            .output();
        match build_out {
            Ok(out)
                if out.status.success()
                    && is_valid_ui_bundle(tmp_pwa.path(), UiBundleKind::LegacyPwa)? =>
            {
                atomic_install_ui_bundle(tmp_pwa.path(), install_dir, UiBundleKind::LegacyPwa)?;
            }
            Ok(out) => {
                if !json {
                    eprintln!(
                        "warning: PWA wasm32 bundle build failed (skipping share/mudroom/pwa install): {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
            }
            Err(err) => {
                if !json {
                    eprintln!(
                        "warning: failed running build-wasm.sh (skipping share/mudroom/pwa install): {err}"
                    );
                }
            }
        }
        return Ok(());
    }
    if dist_cand.is_dir() && is_valid_ui_bundle(&dist_cand, UiBundleKind::LegacyPwa)? {
        atomic_install_ui_bundle(&dist_cand, install_dir, UiBundleKind::LegacyPwa)?;
    }
    Ok(())
}

fn run_status(
    install_dir: &Path,
    receipt_path: &Path,
    receipt: Option<InstallReceipt>,
    channel: InstallChannel,
    src_override: Option<&Path>,
    json: bool,
) -> Result<()> {
    let binary_path = install_dir.join(BIN_NAME);
    let lkg_path = install_dir.join(LKG_BACKUP_NAME);
    let (_, web_bundle_path, _) = ui_bundle_paths_for_install_dir(install_dir, UiBundleKind::Web)?;
    let web_bundle_exists = has_installed_web_bundle(install_dir);
    let src_dir = match src_override {
        Some(p) => p.to_path_buf(),
        None => default_src_dir(receipt.as_ref())?,
    };
    let rep = UpgradeStatusReport {
        ok: true,
        current_version: installed_version_for_dir(install_dir, receipt.as_ref()),
        binary_exists: binary_path.is_file(),
        binary_path,
        install_dir: install_dir.to_path_buf(),
        lkg_exists: lkg_path.is_file(),
        lkg_path,
        web_bundle_path,
        web_bundle_exists,
        receipt_path: receipt_path.to_path_buf(),
        active_channel: channel,
        src_exists: src_dir.join(".git").exists(),
        src_dir,
        receipt,
    };

    emit(json, &rep, || {
        let t = Theme::stdout();
        let g = t.glyphs();
        if t.is_human() {
            let mut rows = vec![
                ("Version", t.code(&rep.current_version)),
                ("Channel", t.accent(rep.active_channel.as_str())),
                (
                    "Binary",
                    if rep.binary_exists {
                        format!("{} {}", t.ok(g.ok), rep.binary_path.display())
                    } else {
                        format!(
                            "{} {} (not found)",
                            t.warn(g.warn),
                            rep.binary_path.display()
                        )
                    },
                ),
                (
                    "LKG backup",
                    if rep.lkg_exists {
                        format!("{} {}", t.ok(g.ok), rep.lkg_path.display())
                    } else {
                        t.dim("none")
                    },
                ),
                (
                    "Web UI",
                    if rep.web_bundle_exists {
                        format!("{} {}", t.ok(g.ok), rep.web_bundle_path.display())
                    } else {
                        format!(
                            "{} {} (missing)",
                            t.warn(g.warn),
                            rep.web_bundle_path.display()
                        )
                    },
                ),
                ("Receipt", t.dim(&rep.receipt_path.display().to_string())),
                (
                    "Source dir",
                    if rep.src_exists {
                        format!("{} {}", t.ok(g.ok), rep.src_dir.display())
                    } else {
                        t.dim(&format!("{} (not cloned)", rep.src_dir.display()))
                    },
                ),
            ];
            if let Some(ref r) = rep.receipt
                && let Some(ref c) = r.commit
            {
                rows.push(("Commit", t.dim(short_sha(c))));
            }
            println!("{}", t.card("mud upgrade status", None, &rows));
        } else {
            println!(
                "upgrade status: version={} channel={} binary={} exists={} lkg={} lkg_exists={} web={} web_exists={} receipt={}",
                rep.current_version,
                rep.active_channel.as_str(),
                rep.binary_path.display(),
                rep.binary_exists,
                rep.lkg_path.display(),
                rep.lkg_exists,
                rep.web_bundle_path.display(),
                rep.web_bundle_exists,
                rep.receipt_path.display(),
            );
        }
    })
}

fn run_rollback(
    install_dir: &Path,
    receipt_path: &Path,
    receipt: Option<&InstallReceipt>,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let target_bin = install_dir.join(BIN_NAME);
    let lkg_bin = install_dir.join(LKG_BACKUP_NAME);
    let meta = fs::symlink_metadata(&lkg_bin)
        .with_context(|| format!("LKG backup '{}' does not exist", lkg_bin.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
        bail!("LKG backup '{}' is invalid or empty", lkg_bin.display());
    }

    let restored_version = probe_binary_version(&lkg_bin, !dry_run)?;
    let from_version = installed_version_for_dir(install_dir, receipt);
    let active_channel = receipt.map_or(InstallChannel::Release, |r| r.channel);

    if dry_run {
        let rep = UpgradeActionReport {
            ok: true,
            action: "rollback",
            channel: active_channel,
            changed: false,
            dry_run: true,
            current_version: from_version.clone(),
            target_version: restored_version.clone(),
            commit: None,
            sha256: None,
            binary_path: target_bin,
            lkg_path: lkg_bin,
            receipt_path: receipt_path.to_path_buf(),
            src_dir: receipt.and_then(|r| r.src_dir.clone()),
            source_url: None,
            warnings: Vec::new(),
        };
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{} rollback {} {} {} ({})",
                t.warn("[dry-run]"),
                t.dim(&from_version),
                t.dim(t.glyphs().arrow),
                t.code(&restored_version),
                rep.lkg_path.display(),
            );
        });
    }

    fs::create_dir_all(install_dir)?;
    let staged = stage_executable_in(install_dir, &lkg_bin)?;
    staged
        .persist(&target_bin)
        .map_err(|e| e.error)
        .with_context(|| {
            format!(
                "restore '{}' onto '{}'",
                lkg_bin.display(),
                target_bin.display()
            )
        })?;
    rollback_ui_bundles(install_dir)?;

    let next_receipt = InstallReceipt {
        schema_version: INSTALL_RECEIPT_SCHEMA_VERSION,
        channel: active_channel,
        version: restored_version.clone(),
        commit: None,
        install_dir: install_dir.to_path_buf(),
        src_dir: receipt.and_then(|r| r.src_dir.clone()),
        updated_at: now_utc_iso8601(),
    };
    write_install_receipt(receipt_path, &next_receipt)?;

    let warnings = collect_upgrade_warnings(install_dir);
    let rep = UpgradeActionReport {
        ok: true,
        action: "rollback",
        channel: active_channel,
        changed: true,
        dry_run: false,
        current_version: from_version,
        target_version: restored_version.clone(),
        commit: None,
        sha256: None,
        binary_path: target_bin,
        lkg_path: lkg_bin,
        receipt_path: receipt_path.to_path_buf(),
        src_dir: next_receipt.src_dir,
        source_url: None,
        warnings: warnings.clone(),
    };
    emit(json, &rep, || {
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
                "rolled back {} to {} ({})",
                t.bold("mud"),
                t.code(&restored_version),
                rep.binary_path.display()
            ))
        );
        print_upgrade_warnings_human(&warnings);
    })
}

fn release_installed_version_matches(
    install_dir: &Path,
    receipt: Option<&InstallReceipt>,
    tag: &str,
) -> bool {
    let target_bin = install_dir.join(BIN_NAME);
    if !target_bin.is_file() {
        return false;
    }
    let Some(probed) = probe_installed_binary_version(&target_bin) else {
        return false;
    };
    if let Some(r) = receipt.filter(|r| r.install_dir == install_dir) {
        return r.channel == InstallChannel::Release
            && versions_match(tag, &r.version)
            && versions_match(tag, &probed);
    }
    versions_match(tag, &probed)
}

fn run_check_release(
    args: &UpgradeArgs,
    install_dir: &Path,
    receipt: Option<&InstallReceipt>,
    json: bool,
) -> Result<()> {
    let target = current_target_triple()?;
    let base_url = resolve_release_base_url(args)?;
    let sp = Spinner::start_if(!json, "Checking latest mud release...");
    let latest_tag = resolve_latest_release_tag(&base_url, target)?;
    sp.finish_clear();

    let from_version = installed_version_for_dir(install_dir, receipt);
    let available = !release_installed_version_matches(install_dir, receipt, &latest_tag)
        || !has_installed_web_bundle(install_dir);
    let rep = UpgradeCheckReport {
        ok: true,
        channel: InstallChannel::Release,
        available,
        current_version: from_version,
        current_commit: None,
        target_version: latest_tag.clone(),
        target_commit: None,
        target_triple: Some(target),
        source: base_url,
    };
    emit(json, &rep, || {
        let t = Theme::stdout();
        let g = t.glyphs();
        if rep.available {
            println!(
                "{} {} {} {} {} {}",
                t.warn(g.step),
                t.bold("upgrade available"),
                t.dim("(release)"),
                t.dim(&rep.current_version),
                t.dim(g.arrow),
                t.code(&rep.target_version),
            );
            println!("{}", t.hint_line("run `mud upgrade --release` to install"));
        } else {
            println!(
                "{}",
                t.ok_line(&format!(
                    "up-to-date (release {})",
                    t.code(&rep.current_version)
                ))
            );
        }
    })
}

fn run_upgrade_release(
    args: &UpgradeArgs,
    install_dir: &Path,
    receipt_path: &Path,
    receipt: Option<&InstallReceipt>,
    json: bool,
) -> Result<()> {
    let target = current_target_triple()?;
    let base_url = resolve_release_base_url(args)?;

    let tag = match args.version.as_deref() {
        Some(v) => normalize_release_tag(v)?,
        None => {
            let sp = Spinner::start_if(!json, "Checking latest mud release...");
            let latest = resolve_latest_release_tag(&base_url, target);
            sp.finish_clear();
            latest?
        }
    };

    let target_bin = install_dir.join(BIN_NAME);
    let lkg_bin = install_dir.join(LKG_BACKUP_NAME);
    let preserved_src_dir = receipt.and_then(|r| r.src_dir.clone());
    let from_version = installed_version_for_dir(install_dir, receipt);
    let installed_matches = release_installed_version_matches(install_dir, receipt, &tag);

    if !args.force && installed_matches && has_installed_web_bundle(install_dir) {
        let warnings = collect_upgrade_warnings(install_dir);
        let rep = UpgradeActionReport {
            ok: true,
            action: "upgrade",
            channel: InstallChannel::Release,
            changed: false,
            dry_run: args.dry_run,
            current_version: from_version,
            target_version: tag.clone(),
            commit: None,
            sha256: None,
            binary_path: target_bin,
            lkg_path: lkg_bin,
            receipt_path: receipt_path.to_path_buf(),
            src_dir: preserved_src_dir,
            source_url: Some(base_url),
            warnings: warnings.clone(),
        };
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{}",
                t.ok_line(&format!("mud is already up-to-date ({})", t.code(&tag)))
            );
            print_upgrade_warnings_human(&warnings);
        });
    }

    if args.dry_run {
        let rep = UpgradeActionReport {
            ok: true,
            action: "upgrade",
            channel: InstallChannel::Release,
            changed: false,
            dry_run: true,
            current_version: from_version.clone(),
            target_version: tag.clone(),
            commit: None,
            sha256: None,
            binary_path: target_bin,
            lkg_path: lkg_bin,
            receipt_path: receipt_path.to_path_buf(),
            src_dir: preserved_src_dir,
            source_url: Some(format!(
                "{base_url}/download/{tag}/mud-{tag}-{target}.tar.gz"
            )),
            warnings: Vec::new(),
        };
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{} upgrade release {} {} {} ({target}) -> {}",
                t.warn("[dry-run]"),
                t.dim(&from_version),
                t.dim(t.glyphs().arrow),
                t.code(&tag),
                rep.binary_path.display(),
            );
        });
    }

    let tmp_dir = TempDir::new().context("create staging tempdir")?;
    let sp = Spinner::start_if(
        !json,
        format!("Downloading and verifying mud {tag} ({target})..."),
    );
    let (archive_path, _asset_name, sha256) =
        match download_verified_release_archive(&base_url, &tag, target, tmp_dir.path()) {
            Ok(v) => v,
            Err(err) => {
                sp.finish_clear();
                return Err(err);
            }
        };
    sp.set_message(format!("Extracting and verifying mud {tag}..."));
    let extracted = match extract_verified_archive(&archive_path, tmp_dir.path(), &tag, target) {
        Ok(v) => v,
        Err(err) => {
            sp.finish_clear();
            return Err(err);
        }
    };
    if let Err(err) = verify_candidate_binary(&extracted.bin_path) {
        sp.finish_clear();
        return Err(err);
    }
    sp.set_message("Installing mud binary...");
    let had_prior_bin = fs::symlink_metadata(&target_bin).is_ok();
    let (installed_bin, lkg_path) = match atomic_install_binary(&extracted.bin_path, install_dir) {
        Ok(v) => v,
        Err(err) => {
            sp.finish_clear();
            return Err(err);
        }
    };
    if let Some((kind, ref bundle_src)) = extracted.ui_bundle {
        sp.set_message(format!("Installing mudroom {} bundle...", kind.label()));
        if let Err(err) = atomic_install_ui_bundle(bundle_src, install_dir, kind) {
            rollback_binary_after_bundle_failure(
                had_prior_bin,
                &installed_bin,
                &lkg_path,
                install_dir,
            );
            sp.finish_clear();
            return Err(err);
        }
    }
    sp.finish_clear();

    let next_receipt = InstallReceipt {
        schema_version: INSTALL_RECEIPT_SCHEMA_VERSION,
        channel: InstallChannel::Release,
        version: tag.clone(),
        commit: None,
        install_dir: install_dir.to_path_buf(),
        src_dir: preserved_src_dir.clone(),
        updated_at: now_utc_iso8601(),
    };
    write_install_receipt(receipt_path, &next_receipt)?;

    let warnings = collect_upgrade_warnings(install_dir);
    let rep = UpgradeActionReport {
        ok: true,
        action: "upgrade",
        channel: InstallChannel::Release,
        changed: true,
        dry_run: false,
        current_version: from_version,
        target_version: tag.clone(),
        commit: None,
        sha256: Some(sha256.clone()),
        binary_path: installed_bin,
        lkg_path,
        receipt_path: receipt_path.to_path_buf(),
        src_dir: preserved_src_dir,
        source_url: Some(base_url),
        warnings: warnings.clone(),
    };
    emit(json, &rep, || {
        let t = Theme::stdout();
        let g = t.glyphs();
        if versions_match(&rep.current_version, &tag) {
            println!(
                "{}",
                t.ok_line(&format!(
                    "reinstalled {} {} (sha256 {})",
                    t.bold("mud"),
                    t.code(&tag),
                    t.dim(short_sha(&sha256)),
                ))
            );
        } else {
            println!(
                "{}",
                t.ok_line(&format!(
                    "upgraded {} {} {} {} (sha256 {})",
                    t.bold("mud"),
                    t.dim(&rep.current_version),
                    t.dim(g.arrow),
                    t.code(&tag),
                    t.dim(short_sha(&sha256)),
                ))
            );
        }
        print_upgrade_warnings_human(&warnings);
    })
}

fn git_ls_remote_head(git_url: &str) -> Result<String> {
    let out = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["ls-remote", "--", git_url, "HEAD"])
        .stdin(Stdio::null())
        .output()
        .context("run `git ls-remote` (is git installed?)")?;
    if !out.status.success() {
        bail!(
            "`git ls-remote` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let sha = stdout
        .split_whitespace()
        .next()
        .map(str::trim)
        .filter(|s| s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow!("remote '{git_url}' returned no HEAD commit"))?;
    Ok(sha.to_owned())
}

fn git_rev_parse_head(src_dir: &Path) -> Result<String> {
    let out = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(src_dir)
        .args(["rev-parse", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .context("run `git rev-parse HEAD`")?;
    if !out.status.success() {
        bail!(
            "`git rev-parse HEAD` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn resolve_workspace_maj_min(src_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(src_dir.join("Cargo.toml")).ok()?;
    let val: toml::Value = toml::from_str(&raw).ok()?;
    let ver = val
        .get("workspace")?
        .get("package")?
        .get("version")?
        .as_str()?
        .trim();
    let mut parts = ver.split('.');
    let (Some(maj), Some(min)) = (parts.next(), parts.next()) else {
        return None;
    };
    if maj.is_empty() || min.is_empty() {
        return None;
    }
    Some(format!("{maj}.{min}"))
}

fn short_git_sha(sha: &str) -> &str {
    let trimmed = sha.trim();
    match trimmed.char_indices().nth(7) {
        Some((idx, _)) => &trimmed[..idx],
        None => trimmed,
    }
}

fn resolve_head_build_version(src_dir: &Path, head_commit: &str) -> String {
    let short = short_git_sha(head_commit);
    let maj_min = resolve_workspace_maj_min(src_dir).unwrap_or_else(|| "0.1".to_owned());
    let is_shallow = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(src_dir)
        .args(["rev-parse", "--is-shallow-repository"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "true");
    if !is_shallow
        && let Ok(out) = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .arg("-C")
            .arg(src_dir)
            .args(["rev-list", "--count", "HEAD"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        && out.status.success()
        && let Ok(count) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>()
        && count > 0
    {
        return format!("{maj_min}.{count}+g{short}");
    }
    format!("{maj_min}.0-head+g{short}")
}

fn run_check_head(
    args: &UpgradeArgs,
    install_dir: &Path,
    receipt: Option<&InstallReceipt>,
    json: bool,
) -> Result<()> {
    let git_url = resolve_git_url(args)?;
    let sp = Spinner::start_if(!json, "Checking upstream git HEAD...");
    let remote_sha = git_ls_remote_head(&git_url);
    sp.finish_clear();
    let remote_sha = remote_sha?;

    let target_bin = install_dir.join(BIN_NAME);
    let from_version = installed_version_for_dir(install_dir, receipt);
    let local_commit = receipt
        .filter(|r| r.channel == InstallChannel::Head && r.install_dir == install_dir)
        .and_then(|r| r.commit.clone());
    let available = local_commit.as_deref() != Some(remote_sha.as_str())
        || !target_bin.is_file()
        || !has_installed_web_bundle(install_dir);

    let rep = UpgradeCheckReport {
        ok: true,
        channel: InstallChannel::Head,
        available,
        current_version: from_version,
        current_commit: local_commit.clone(),
        target_version: format!("head:{}", short_sha(&remote_sha)),
        target_commit: Some(remote_sha.clone()),
        target_triple: None,
        source: git_url,
    };
    emit(json, &rep, || {
        let t = Theme::stdout();
        let g = t.glyphs();
        if rep.available {
            let cur = local_commit.as_deref().map_or("none", short_sha);
            println!(
                "{} {} {} {} {} {}",
                t.warn(g.step),
                t.bold("upgrade available"),
                t.dim("(head)"),
                t.dim(cur),
                t.dim(g.arrow),
                t.code(short_sha(&remote_sha)),
            );
            println!(
                "{}",
                t.hint_line("run `mud upgrade --head` to build & install")
            );
        } else {
            println!(
                "{}",
                t.ok_line(&format!(
                    "up-to-date (head {})",
                    t.code(short_sha(&remote_sha))
                ))
            );
        }
    })
}

fn run_upgrade_head(
    args: &UpgradeArgs,
    install_dir: &Path,
    receipt_path: &Path,
    receipt: Option<&InstallReceipt>,
    json: bool,
) -> Result<()> {
    let git_url = resolve_git_url(args)?;
    let src_dir = match args.src_dir.as_deref() {
        Some(p) => p.to_path_buf(),
        None => default_src_dir(receipt)?,
    };
    let target_bin = install_dir.join(BIN_NAME);
    let lkg_bin = install_dir.join(LKG_BACKUP_NAME);
    let from_version = installed_version_for_dir(install_dir, receipt);
    let prev_commit = receipt
        .filter(|r| r.channel == InstallChannel::Head && r.install_dir == install_dir)
        .and_then(|r| r.commit.clone());

    if args.dry_run {
        let sp = Spinner::start_if(!json, "Checking upstream git HEAD...");
        let remote_sha = git_ls_remote_head(&git_url);
        sp.finish_clear();
        let remote_sha = remote_sha?;
        let rep = UpgradeActionReport {
            ok: true,
            action: "upgrade",
            channel: InstallChannel::Head,
            changed: false,
            dry_run: true,
            current_version: from_version.clone(),
            target_version: format!("head:{}", short_sha(&remote_sha)),
            commit: Some(remote_sha.clone()),
            sha256: None,
            binary_path: target_bin,
            lkg_path: lkg_bin,
            receipt_path: receipt_path.to_path_buf(),
            src_dir: Some(src_dir),
            source_url: Some(git_url),
            warnings: Vec::new(),
        };
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{} upgrade head {} {} {} -> {}",
                t.warn("[dry-run]"),
                t.dim(&from_version),
                t.dim(t.glyphs().arrow),
                t.code(short_sha(&remote_sha)),
                rep.binary_path.display(),
            );
        });
    }

    let sp = Spinner::start_if(
        !json,
        format!("Syncing source checkout ({})...", src_dir.display()),
    );
    if !src_dir.join(".git").exists() {
        if let Some(parent) = src_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let clone_out = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["clone", "--", &git_url])
            .arg(&src_dir)
            .stdin(Stdio::null())
            .output()
            .context("run `git clone` for --head")?;
        if !clone_out.status.success() {
            sp.finish_clear();
            bail!(
                "`git clone` failed: {}",
                String::from_utf8_lossy(&clone_out.stderr).trim()
            );
        }
    } else {
        if !args.force {
            let st_out = Command::new("git")
                .env("GIT_TERMINAL_PROMPT", "0")
                .arg("-C")
                .arg(&src_dir)
                .args(["status", "--porcelain"])
                .stdin(Stdio::null())
                .output()
                .context("check git status in managed source dir")?;
            if !st_out.status.success() || !st_out.stdout.is_empty() {
                sp.finish_clear();
                bail!(
                    "managed source directory '{}' has local changes (pass --force to override)",
                    src_dir.display()
                );
            }
        }
        let fetch_out = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .arg("-C")
            .arg(&src_dir)
            .args(["fetch", "--quiet", "--", &git_url, "HEAD"])
            .stdin(Stdio::null())
            .output()
            .context("run `git fetch` for --head")?;
        if !fetch_out.status.success() {
            sp.finish_clear();
            bail!(
                "`git fetch` failed: {}",
                String::from_utf8_lossy(&fetch_out.stderr).trim()
            );
        }
        let ff_out = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .arg("-C")
            .arg(&src_dir)
            .args(["merge", "--ff-only", "FETCH_HEAD"])
            .stdin(Stdio::null())
            .output()
            .context("fast-forward managed source checkout")?;
        if !ff_out.status.success() {
            if args.force {
                let co_out = Command::new("git")
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .arg("-C")
                    .arg(&src_dir)
                    .args(["checkout", "--quiet", "--force", "--detach", "FETCH_HEAD"])
                    .stdin(Stdio::null())
                    .output()
                    .context("detach managed source checkout to FETCH_HEAD")?;
                if !co_out.status.success() {
                    sp.finish_clear();
                    bail!(
                        "`git checkout FETCH_HEAD` failed: {}",
                        String::from_utf8_lossy(&co_out.stderr).trim()
                    );
                }
            } else {
                sp.finish_clear();
                bail!(
                    "cannot fast-forward '{}' to upstream HEAD (pass --force to reset detached)",
                    src_dir.display()
                );
            }
        }
    }

    let head_commit = match git_rev_parse_head(&src_dir) {
        Ok(c) => c,
        Err(err) => {
            sp.finish_clear();
            return Err(err);
        }
    };
    if !args.force
        && let Some(r) = receipt
        && r.channel == InstallChannel::Head
        && r.install_dir == install_dir
        && r.commit.as_deref() == Some(head_commit.as_str())
        && target_bin.is_file()
        && probe_installed_binary_version(&target_bin).is_some_and(|v| v == r.version)
        && has_installed_web_bundle(install_dir)
    {
        sp.finish_clear();
        let warnings = collect_upgrade_warnings(install_dir);
        let rep = UpgradeActionReport {
            ok: true,
            action: "upgrade",
            channel: InstallChannel::Head,
            changed: false,
            dry_run: false,
            current_version: from_version,
            target_version: r.version.clone(),
            commit: Some(head_commit.clone()),
            sha256: None,
            binary_path: target_bin,
            lkg_path: lkg_bin,
            receipt_path: receipt_path.to_path_buf(),
            src_dir: Some(src_dir),
            source_url: Some(git_url),
            warnings: warnings.clone(),
        };
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{}",
                t.ok_line(&format!(
                    "mud is already up-to-date (head {})",
                    t.code(short_sha(&head_commit))
                ))
            );
            print_upgrade_warnings_human(&warnings);
        });
    }

    sp.set_message("Building mud (--locked --release)...");
    let cargo_bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let head_build_version = resolve_head_build_version(&src_dir, &head_commit);
    let build_out = Command::new(&cargo_bin)
        .current_dir(&src_dir)
        .env("MUDROOM_RELEASE_VERSION", &head_build_version)
        .args([
            "build",
            "--locked",
            "--release",
            "-p",
            "mudroom-cli",
            "--bin",
            "mud",
        ])
        .stdin(Stdio::null())
        .output()
        .context("run `cargo build --locked --release -p mudroom-cli --bin mud`");
    let build_out = match build_out {
        Ok(v) => v,
        Err(err) => {
            sp.finish_clear();
            return Err(err);
        }
    };
    if !build_out.status.success() {
        sp.finish_clear();
        bail!(
            "`cargo build --locked --release -p mudroom-cli` failed:\n{}",
            String::from_utf8_lossy(&build_out.stderr).trim()
        );
    }

    let target_dir = match resolve_cargo_target_dir(&cargo_bin, &src_dir) {
        Ok(d) => d,
        Err(err) => {
            sp.finish_clear();
            return Err(err);
        }
    };
    let built_bin = target_dir.join("release").join(BIN_NAME);
    let built_ver = match verify_candidate_binary(&built_bin) {
        Ok(v) => v,
        Err(err) => {
            sp.finish_clear();
            return Err(err);
        }
    };
    sp.set_message("Installing mud binary...");
    let had_prior_bin = fs::symlink_metadata(&target_bin).is_ok();
    let (installed_bin, lkg_path) = match atomic_install_binary(&built_bin, install_dir) {
        Ok(v) => v,
        Err(err) => {
            sp.finish_clear();
            return Err(err);
        }
    };
    if let Err(err) = install_head_ui_bundle(&src_dir, install_dir, json) {
        rollback_binary_after_bundle_failure(had_prior_bin, &installed_bin, &lkg_path, install_dir);
        sp.finish_clear();
        return Err(err);
    }
    sp.finish_clear();

    let next_receipt = InstallReceipt {
        schema_version: INSTALL_RECEIPT_SCHEMA_VERSION,
        channel: InstallChannel::Head,
        version: built_ver.clone(),
        commit: Some(head_commit.clone()),
        install_dir: install_dir.to_path_buf(),
        src_dir: Some(src_dir.clone()),
        updated_at: now_utc_iso8601(),
    };
    write_install_receipt(receipt_path, &next_receipt)?;

    let warnings = collect_upgrade_warnings(install_dir);
    let rep = UpgradeActionReport {
        ok: true,
        action: "upgrade",
        channel: InstallChannel::Head,
        changed: true,
        dry_run: false,
        current_version: from_version,
        target_version: built_ver.clone(),
        commit: Some(head_commit.clone()),
        sha256: None,
        binary_path: installed_bin,
        lkg_path,
        receipt_path: receipt_path.to_path_buf(),
        src_dir: Some(src_dir),
        source_url: Some(git_url),
        warnings: warnings.clone(),
    };
    emit(json, &rep, || {
        let t = Theme::stdout();
        let g = t.glyphs();
        if rep.current_version == built_ver {
            if prev_commit.as_deref() == Some(head_commit.as_str()) {
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "reinstalled {} {} (commit {})",
                        t.bold("mud"),
                        t.code(&built_ver),
                        t.dim(short_sha(&head_commit)),
                    ))
                );
            } else if let Some(prev) = prev_commit.as_deref() {
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "upgraded {} {} ({} {} {})",
                        t.bold("mud"),
                        t.code(&built_ver),
                        t.dim(short_sha(prev)),
                        t.dim(g.arrow),
                        t.code(short_sha(&head_commit)),
                    ))
                );
            } else {
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "upgraded {} {} (commit {})",
                        t.bold("mud"),
                        t.code(&built_ver),
                        t.dim(short_sha(&head_commit)),
                    ))
                );
            }
        } else {
            println!(
                "{}",
                t.ok_line(&format!(
                    "upgraded {} {} {} {} (commit {})",
                    t.bold("mud"),
                    t.dim(&rep.current_version),
                    t.dim(g.arrow),
                    t.code(&built_ver),
                    t.dim(short_sha(&head_commit)),
                ))
            );
        }
        print_upgrade_warnings_human(&warnings);
    })
}

fn resolve_cargo_target_dir(cargo_bin: &std::ffi::OsStr, src_dir: &Path) -> Result<PathBuf> {
    if let Some(td) = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(td);
        return Ok(if p.is_absolute() { p } else { src_dir.join(p) });
    }
    let meta = Command::new(cargo_bin)
        .current_dir(src_dir)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .stdin(Stdio::null())
        .output();
    if let Ok(out) = meta
        && out.status.success()
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(td) = v.get("target_directory").and_then(|x| x.as_str())
    {
        return Ok(PathBuf::from(td));
    }
    Ok(src_dir.join("target"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_tag_and_sha256_parsing_work() {
        assert_eq!(normalize_release_tag("0.2.1").unwrap(), "v0.2.1");
        assert_eq!(normalize_release_tag("V1.0.0-rc1").unwrap(), "v1.0.0-rc1");
        assert!(normalize_release_tag("../evil").is_err());
        assert!(normalize_release_tag("").is_err());

        let digest = "a".repeat(64);
        let asset = "mud-v0.2.1-x86_64-unknown-linux-gnu.tar.gz";
        let sum_text = format!("{digest}  {asset}\n");
        assert_eq!(
            parse_sha256_file(sum_text.as_bytes(), asset).unwrap(),
            digest
        );
        assert_eq!(parse_sha256_file(digest.as_bytes(), asset).unwrap(), digest);
        assert!(parse_sha256_file(b"not-a-digest\n", asset).is_err());
    }

    #[test]
    fn github_token_only_sent_to_official_https_hosts() {
        assert!(github_token_if_allowed("http://127.0.0.1:8080/releases").is_none());
        assert!(github_token_if_allowed("https://evil.example.com/releases").is_none());
        assert!(github_token_if_allowed("https://github.com:8443/libimg/mudroom").is_none());
        assert!(is_github_auth_url("https://github.com/libimg/mudroom"));
        assert!(is_github_auth_url(
            "https://api.github.com/repos/libimg/mudroom"
        ));
        assert!(!is_github_auth_url("http://github.com/libimg/mudroom"));
        assert!(!is_github_auth_url(
            "https://github.com.evil.com/libimg/mudroom"
        ));
        assert!(!is_github_auth_url(
            "https://github.com:8443/libimg/mudroom"
        ));
        assert!(validate_http_url("http://127.0.0.1:9999/releases", "test").is_ok());
        assert!(validate_http_url("http://example.com/releases", "test").is_err());

        assert!(validate_git_url("ssh://git@github.com/libimg/mudroom.git").is_ok());
        assert!(validate_git_url("git://github.com/libimg/mudroom.git").is_err());
        assert!(validate_git_url("https://user@github.com/libimg/mudroom.git").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn validate_tar_entries_rejects_symlinks_and_traversal() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("mud")).unwrap();
        let symlink_archive = tmp.path().join("evil-symlink.tar.gz");
        let st = Command::new("tar")
            .args(["-czf"])
            .arg(&symlink_archive)
            .arg("-C")
            .arg(&src)
            .arg("mud")
            .status()
            .unwrap();
        assert!(st.success());
        let err = validate_tar_entries(&symlink_archive).unwrap_err();
        assert!(
            err.to_string().contains("non-regular"),
            "expected symlink rejection, got: {err}"
        );

        let trav_src = tmp.path().join("trav");
        fs::create_dir_all(&trav_src).unwrap();
        fs::write(trav_src.join("mud"), b"bin").unwrap();
        let trav_archive = tmp.path().join("evil-trav.tar.gz");
        let st = Command::new("tar")
            .args(["-czf"])
            .arg(&trav_archive)
            .arg("-C")
            .arg(&trav_src)
            .arg("--transform=s|^|../|")
            .arg("mud")
            .status();
        if let Ok(status) = st
            && status.success()
        {
            let err = validate_tar_entries(&trav_archive).unwrap_err();
            assert!(
                err.to_string().contains("path traversal"),
                "expected traversal rejection, got: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn extract_and_atomic_install_and_rollback_web_bundle() {
        let tmp = TempDir::new().unwrap();
        let target = current_target_triple().unwrap();
        let tag = "v0.2.0";
        let pkg_name = format!("mud-{tag}-{target}");
        let pkg_root = tmp.path().join("pkg").join(&pkg_name);
        fs::create_dir_all(pkg_root.join("bin")).unwrap();
        fs::create_dir_all(pkg_root.join("share/mudroom/web/src")).unwrap();
        fs::write(pkg_root.join("bin/mud"), "#!/bin/sh\necho 'mud 0.2.0'\n").unwrap();
        fs::write(
            pkg_root.join("share/mudroom/web/index.html"),
            "<html>v2</html>",
        )
        .unwrap();
        fs::write(
            pkg_root.join("share/mudroom/web/src/app.js"),
            "export const v = 2;\n",
        )
        .unwrap();
        fs::write(
            pkg_root.join("share/mudroom/web/sw.js"),
            "const CACHE_NAME = 'mudroom-web-shell-0123456789abcdef';",
        )
        .unwrap();

        let archive = tmp.path().join(format!("{pkg_name}.tar.gz"));
        let st = Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(tmp.path().join("pkg"))
            .arg(&pkg_name)
            .status()
            .unwrap();
        assert!(st.success());

        let prefix = tmp.path().join("prefix");
        let install_dir = prefix.join("bin");
        let existing_web = prefix.join("share/mudroom/web");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(existing_web.join("src")).unwrap();
        fs::write(existing_web.join("index.html"), "<html>v1</html>").unwrap();
        fs::write(existing_web.join("src/app.js"), "export const v = 1;\n").unwrap();

        let stage = TempDir::new().unwrap();
        let extracted = extract_verified_archive(&archive, stage.path(), tag, target).unwrap();
        let (kind, web_src) = extracted.ui_bundle.expect("archive must include ui_bundle");
        assert_eq!(kind, UiBundleKind::Web);
        atomic_install_binary(&extracted.bin_path, &install_dir).unwrap();
        let installed_web = atomic_install_ui_bundle(&web_src, &install_dir, kind).unwrap();
        assert_eq!(
            fs::read_to_string(installed_web.join("index.html")).unwrap(),
            "<html>v2</html>"
        );
        assert_eq!(
            fs::read_to_string(prefix.join("share/mudroom/.web.lkg/index.html")).unwrap(),
            "<html>v1</html>"
        );

        rollback_ui_bundles(&install_dir).unwrap();
        assert_eq!(
            fs::read_to_string(installed_web.join("index.html")).unwrap(),
            "<html>v1</html>"
        );

        // Symlink inside Web UI bundle must fail closed.
        let evil_web = tmp.path().join("evil-web");
        fs::create_dir_all(evil_web.join("src")).unwrap();
        fs::write(evil_web.join("index.html"), "ok").unwrap();
        fs::write(evil_web.join("src/app.js"), "export {};\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", evil_web.join("leak.txt")).unwrap();
        let err = atomic_install_ui_bundle(&evil_web, &install_dir, UiBundleKind::Web).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        // Symlinked install_dir resolves to canonical prefix's share/mudroom/web (P1.3).
        let bin_symlink = tmp.path().join("bin_link");
        std::os::unix::fs::symlink(&install_dir, &bin_symlink).unwrap();
        let (_share, sym_web, _) =
            ui_bundle_paths_for_install_dir(&bin_symlink, UiBundleKind::Web).unwrap();
        assert_eq!(
            sym_web,
            fs::canonicalize(&prefix).unwrap().join("share/mudroom/web")
        );

        // Failed bundle install rolls back binary to LKG (P1.2).
        fs::write(install_dir.join("mud"), "#!/bin/sh\necho 'mud 0.1.0'\n").unwrap();
        let had_prior = true;
        let (inst_bin, lkg_bin) = atomic_install_binary(&extracted.bin_path, &install_dir).unwrap();
        assert_eq!(
            fs::read_to_string(&inst_bin).unwrap(),
            "#!/bin/sh\necho 'mud 0.2.0'\n"
        );
        let bundle_err = atomic_install_ui_bundle(&evil_web, &install_dir, UiBundleKind::Web);
        assert!(bundle_err.is_err());
        rollback_binary_after_bundle_failure(had_prior, &inst_bin, &lkg_bin, &install_dir);
        assert_eq!(
            fs::read_to_string(&inst_bin).unwrap(),
            "#!/bin/sh\necho 'mud 0.1.0'\n"
        );

        // --head helper stamps deterministic cache hash into share/mudroom/web/sw.js.
        let src_repo = tmp.path().join("src_repo");
        fs::create_dir_all(src_repo.join("web/src")).unwrap();
        fs::write(src_repo.join("web/index.html"), "<html>head</html>").unwrap();
        fs::write(src_repo.join("web/src/app.js"), "export const h = 1;\n").unwrap();
        fs::write(
            src_repo.join("web/sw.js"),
            "const CACHE_NAME = 'mudroom-web-shell-dev';\nconst keep = key.startsWith('mudroom-web-shell-');\n",
        )
        .unwrap();
        install_head_ui_bundle(&src_repo, &install_dir, true).unwrap();
        let sw_installed = fs::read_to_string(installed_web.join("sw.js")).unwrap();
        assert!(
            sw_installed.contains("mudroom-web-shell-")
                && !sw_installed.contains("mudroom-web-shell-dev")
                && sw_installed.contains("key.startsWith('mudroom-web-shell-')"),
            "expected hashed cache name and intact prefix check in {sw_installed}"
        );

        // Installing Web bundle retires legacy share/mudroom/pwa to .pwa.lkg and restores on rollback.
        assert!(has_installed_web_bundle(&install_dir));
        let legacy_pwa = prefix.join("share/mudroom/pwa");
        fs::create_dir_all(&legacy_pwa).unwrap();
        fs::write(legacy_pwa.join("index.html"), "<html>old pwa</html>").unwrap();
        fs::write(legacy_pwa.join("mudroom_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        atomic_install_ui_bundle(&web_src, &install_dir, UiBundleKind::Web).unwrap();
        assert!(
            !legacy_pwa.exists(),
            "legacy pwa dir must be retired when Web bundle installs"
        );
        assert!(
            prefix
                .join("share/mudroom/.pwa.lkg/mudroom_ui_bg.wasm")
                .is_file()
        );
        rollback_ui_bundles(&install_dir).unwrap();
        assert!(legacy_pwa.join("mudroom_ui_bg.wasm").is_file());

        // P2-4: Second Web->Web upgrade removes stale .pwa.lkg when legacy pwa is absent.
        atomic_install_ui_bundle(&web_src, &install_dir, UiBundleKind::Web).unwrap();
        assert!(prefix.join("share/mudroom/.pwa.lkg").is_dir());
        atomic_install_ui_bundle(&web_src, &install_dir, UiBundleKind::Web).unwrap();
        assert!(
            !prefix.join("share/mudroom/.pwa.lkg").exists(),
            "stale .pwa.lkg must be cleared on second Web upgrade"
        );
        rollback_ui_bundles(&install_dir).unwrap();
        assert!(!legacy_pwa.exists());

        // P3-1: pid_is_alive rejects 0 and dead PIDs cleanly.
        assert!(!pid_is_alive(0));
        assert!(!pid_is_alive(u32::MAX));
    }

    #[cfg(unix)]
    #[test]
    fn installed_version_and_head_build_version_resolution() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let install_dir = tmp.path().join("bin");
        fs::create_dir_all(&install_dir).unwrap();

        // 1. Missing binary reports "none" and does not match any release tag.
        assert_eq!(installed_version_for_dir(&install_dir, None), "none");
        assert!(!release_installed_version_matches(
            &install_dir,
            None,
            "v0.1.151"
        ));

        // 2. Executable 0.1.0 binary with stale v0.1.151 receipt reports "0.1.0" and forces upgrade.
        let bin = install_dir.join("mud");
        fs::write(&bin, "#!/bin/sh\necho 'mud 0.1.0'\n").unwrap();
        let mut perms = fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin, perms).unwrap();
        let stale_receipt = InstallReceipt {
            schema_version: INSTALL_RECEIPT_SCHEMA_VERSION,
            channel: InstallChannel::Release,
            version: "v0.1.151".to_owned(),
            commit: None,
            install_dir: install_dir.clone(),
            src_dir: None,
            updated_at: "2027-01-01T00:00:00Z".to_owned(),
        };
        assert_eq!(
            installed_version_for_dir(&install_dir, Some(&stale_receipt)),
            "0.1.0"
        );
        assert!(!release_installed_version_matches(
            &install_dir,
            Some(&stale_receipt),
            "v0.1.151"
        ));

        // 3. Matching binary + receipt passes release_installed_version_matches.
        fs::write(&bin, "#!/bin/sh\necho 'mud 0.1.151'\n").unwrap();
        assert_eq!(
            installed_version_for_dir(&install_dir, Some(&stale_receipt)),
            "0.1.151"
        );
        assert!(release_installed_version_matches(
            &install_dir,
            Some(&stale_receipt),
            "v0.1.151"
        ));

        // 4. resolve_head_build_version computes 0.1.<count>+g<sha> on full clone and -head on shallow clone.
        let origin = tmp.path().join("origin");
        fs::create_dir_all(&origin).unwrap();
        fs::write(
            origin.join("Cargo.toml"),
            "[workspace.package]\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let git_in = |dir: &Path, args: &[&str]| {
            let st = Command::new("git")
                .current_dir(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed in {}", dir.display());
        };
        git_in(&origin, &["init", "-q"]);
        git_in(&origin, &["config", "user.name", "Test"]);
        git_in(&origin, &["config", "user.email", "test@example.com"]);
        git_in(&origin, &["add", "Cargo.toml"]);
        git_in(&origin, &["commit", "-q", "-m", "c1"]);
        fs::write(origin.join("README.md"), "hi\n").unwrap();
        git_in(&origin, &["add", "README.md"]);
        git_in(&origin, &["commit", "-q", "-m", "c2"]);

        let sha_out = Command::new("git")
            .current_dir(&origin)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let head_sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_owned();
        let expected_full = format!("0.1.2+g{}", short_git_sha(&head_sha));
        assert_eq!(
            resolve_head_build_version(&origin, &head_sha),
            expected_full
        );

        let shallow = tmp.path().join("shallow");
        let shallow_url = format!("file://{}", origin.display());
        let cl_st = Command::new("git")
            .args(["clone", "--depth=1", "-q", &shallow_url])
            .arg(&shallow)
            .status()
            .unwrap();
        assert!(cl_st.success());
        let expected_shallow = format!("0.1.0-head+g{}", short_git_sha(&head_sha));
        assert_eq!(
            resolve_head_build_version(&shallow, &head_sha),
            expected_shallow
        );
    }
}
