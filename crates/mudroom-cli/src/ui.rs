use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Args;
use mudroom_core::validate_env_name;
use mudroom_server::{WebServerConfig, WebUiServer, browsable_url, resolve_pwa_dir};
use mudroom_ui_core::RouteBuilderState;

use crate::config::{ConfigArgs, load_cfg};
use crate::style::Theme;

const UI_EXAMPLES: &str = "\
Examples:
  mud ui
  mud ui --library /path/to/library.sqlite
  mud ui --open
  mud ui --bind 0.0.0.0 --allow-remote --auth-token-env MUDROOM_UI_TOKEN";

#[derive(Args)]
#[command(after_help = UI_EXAMPLES)]
pub(crate) struct UiArgs {
    /// IP address to bind the Web UI server to (loopback by default; non-loopback requires --allow-remote).
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: IpAddr,
    /// TCP port for the Web UI server (pass 0 to bind an ephemeral port).
    #[arg(long, default_value_t = 7878)]
    pub port: u16,
    /// Directory containing the Web/PWA UI bundle (overrides $MUDROOM_WEB_DIR / $MUDROOM_PWA_DIR).
    #[arg(long)]
    pub pwa_dir: Option<PathBuf>,
    /// Open the Web UI URL in the default browser once bound.
    #[arg(long)]
    pub open: bool,
    /// Allow binding to non-loopback addresses or accepting remote/reverse-proxy `Host` headers.
    #[arg(long)]
    pub allow_remote: bool,
    /// Optional env var holding a bearer token required on `/api/*` requests.
    #[arg(long)]
    pub auth_token_env: Option<String>,
    /// Optional SQLite Library file or directory to pre-open.
    #[arg(
        long = "library",
        visible_alias = "lib",
        alias = "catalog",
        value_name = "PATH"
    )]
    pub catalog: Option<PathBuf>,
    #[command(flatten)]
    pub cfg: ConfigArgs,
}

pub(crate) fn cmd_ui(args: UiArgs, json: bool) -> Result<()> {
    let loaded = load_cfg(&args.cfg)?;
    let default_route = RouteBuilderState::from_mudroom_config(&loaded.config);
    let initial_catalog = args.catalog.map(|p| p.display().to_string());

    if !args.bind.is_loopback() && !args.allow_remote {
        bail!(
            "refusing to bind `mud ui` to non-loopback address {} without --allow-remote \
             (default is 127.0.0.1; for LAN/Tailscale pass --allow-remote and optionally --auth-token-env)",
            args.bind
        );
    }

    let auth_token = load_auth_token(args.auth_token_env.as_deref())?;
    let explicit_web_override = args.pwa_dir.is_some()
        || std::env::var_os("MUDROOM_WEB_DIR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("MUDROOM_PWA_DIR").is_some_and(|v| !v.is_empty());
    let pwa_dir = resolve_pwa_dir(args.pwa_dir.as_deref())?;
    if !json
        && !explicit_web_override
        && pwa_dir.join("mudroom_ui_bg.wasm").is_file()
        && !pwa_dir.join("src/app.js").is_file()
    {
        let t = Theme::stderr();
        let _ = writeln!(
            std::io::stderr(),
            "{}",
            t.warn_line(
                "serving legacy wasm32 PWA bundle (`share/mudroom/web` not found); run `mud upgrade` to install the latest Web UI"
            )
        );
    }

    let server = WebUiServer::start(WebServerConfig {
        bind: args.bind,
        port: args.port,
        allow_remote: args.allow_remote,
        pwa_dir: pwa_dir.clone(),
        mudroom_config: loaded.config,
        config_path: loaded.path,
        config_source: loaded.source.as_str().to_owned(),
        default_route,
        default_catalog: initial_catalog,
        auth_token,
        auth_token_env: args.auth_token_env.clone(),
    })?;

    let bound = server.addr();
    let url = browsable_url(bound);
    let _running_marker = RunningWebUiGuard::acquire(&url, &pwa_dir);
    if json {
        let _ = writeln!(
            std::io::stdout(),
            "{}",
            serde_json::to_string(&serde_json::json!({
                "url": url,
                "bind": bound.to_string(),
                "pwa_dir": pwa_dir.display().to_string(),
            }))?
        );
    } else {
        let t = Theme::stdout();
        if t.is_human() {
            let _ = writeln!(
                std::io::stdout(),
                "{} Mudroom Web UI listening on {}",
                t.ok(t.glyphs().ok),
                t.accent(&url)
            );
            if url != format!("http://{bound}/") {
                let _ = writeln!(
                    std::io::stdout(),
                    "{}",
                    t.dim(&format!("Bound socket: {bound}"))
                );
            }
            let _ = writeln!(
                std::io::stdout(),
                "{}",
                t.dim(&format!("Serving PWA bundle from {}", pwa_dir.display()))
            );
        } else {
            let _ = writeln!(std::io::stdout(), "Mudroom Web UI listening on {url}");
            if url != format!("http://{bound}/") {
                let _ = writeln!(std::io::stdout(), "Bound socket: {bound}");
            }
            let _ = writeln!(
                std::io::stdout(),
                "Serving PWA bundle from {}",
                pwa_dir.display()
            );
        }
    }
    if (!args.bind.is_loopback() || args.allow_remote) && args.auth_token_env.is_none() {
        let t = Theme::stderr();
        let _ = writeln!(
            std::io::stderr(),
            "{}",
            t.warn_line(&format!(
                "serving with remote/proxy Host access ({}) without --auth-token-env; pass --auth-token-env to protect `/api/*`",
                args.bind
            ))
        );
    }
    let _ = std::io::stdout().flush();

    if args.open {
        open_browser(&url);
    }

    server.wait();
    Ok(())
}

struct RunningWebUiGuard {
    path: PathBuf,
    pid: u32,
}

impl RunningWebUiGuard {
    fn acquire(url: &str, pwa_dir: &Path) -> Option<Self> {
        let path = crate::upgrade::ui_web_marker_path().ok()?;
        let parent = path.parent()?;
        fs::create_dir_all(parent).ok()?;
        let pid = std::process::id();
        let marker = crate::upgrade::RunningWebUiMarker {
            pid,
            version: crate::CLI_VERSION.to_owned(),
            url: url.to_owned(),
            pwa_dir: pwa_dir.to_path_buf(),
            started_at: crate::upgrade::now_utc_iso8601(),
        };
        let payload = serde_json::to_vec_pretty(&marker).ok()?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).ok()?;
        tmp.write_all(&payload).ok()?;
        tmp.as_file().sync_all().ok()?;
        tmp.persist(&path).ok()?;
        Some(Self { path, pid })
    }
}

impl Drop for RunningWebUiGuard {
    fn drop(&mut self) {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return;
        };
        if let Ok(marker) = serde_json::from_str::<crate::upgrade::RunningWebUiMarker>(&raw)
            && marker.pid == self.pid
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn load_auth_token(env_name: Option<&str>) -> Result<Option<Arc<str>>> {
    let Some(name) = env_name else {
        return Ok(None);
    };
    validate_env_name(name)?;
    let raw =
        std::env::var(name).with_context(|| format!("--auth-token-env '{name}' is not set"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("--auth-token-env '{name}' is empty");
    }
    Ok(Some(Arc::<str>::from(trimmed)))
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let _ = Command::new("xdg-open").arg(url).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_unit_helpers_and_validation() {
        let err = cmd_ui(
            UiArgs {
                bind: "0.0.0.0".parse().unwrap(),
                port: 0,
                pwa_dir: None,
                open: false,
                allow_remote: false,
                auth_token_env: None,
                catalog: None,
                cfg: ConfigArgs::default(),
            },
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--allow-remote"));
        assert!(load_auth_token(Some("invalid env name!")).is_err());
    }
}
