use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::Args;
use mudroom_core::MudroomConfig;
use serde::Serialize;

#[derive(Args, Clone, Debug, Default)]
pub(crate) struct ConfigArgs {
    /// Path to TOML config file (overrides $MUDROOM_CONFIG and auto-discovery).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    /// Skip all config auto-discovery and $MUDROOM_CONFIG; use built-in defaults.
    #[arg(long, global = true, conflicts_with = "config")]
    pub no_config: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConfigSource {
    Cli,
    Env,
    CwdDot,
    Cwd,
    Xdg,
    Default,
    Disabled,
}

impl ConfigSource {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Env => "env",
            Self::CwdDot => "cwd_dot",
            Self::Cwd => "cwd",
            Self::Xdg => "xdg",
            Self::Default => "default",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LoadedConfig {
    pub config: MudroomConfig,
    pub path: Option<PathBuf>,
    pub source: ConfigSource,
    pub warnings: Vec<String>,
}

pub(crate) fn load_cfg(args: &ConfigArgs) -> Result<LoadedConfig> {
    let env_os = |k: &str| std::env::var_os(k);
    if let Some(loaded) = resolve_explicit(args, &env_os)? {
        return Ok(loaded);
    }
    let cwd = std::env::current_dir().context("resolve current directory for config discovery")?;
    resolve_discovered(&cwd, &env_os)
}

#[cfg(test)]
pub(crate) fn resolve_and_load_with(
    args: &ConfigArgs,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<LoadedConfig> {
    if let Some(loaded) = resolve_explicit(args, env)? {
        return Ok(loaded);
    }
    resolve_discovered(cwd, env)
}

fn resolve_explicit(
    args: &ConfigArgs,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<LoadedConfig>> {
    if args.no_config {
        return Ok(Some(LoadedConfig {
            config: MudroomConfig::default(),
            path: None,
            source: ConfigSource::Disabled,
            warnings: Vec::new(),
        }));
    }
    if let Some(p) = &args.config {
        let cfg = read_parse_required(p)?;
        return Ok(Some(LoadedConfig {
            config: cfg,
            path: Some(p.clone()),
            source: ConfigSource::Cli,
            warnings: Vec::new(),
        }));
    }
    if let Some(raw) = env("MUDROOM_CONFIG").filter(|s| !is_os_blank(s)) {
        let p = PathBuf::from(raw);
        let cfg = read_parse_required(&p)?;
        return Ok(Some(LoadedConfig {
            config: cfg,
            path: Some(p),
            source: ConfigSource::Env,
            warnings: Vec::new(),
        }));
    }
    Ok(None)
}

fn resolve_discovered(cwd: &Path, env: &dyn Fn(&str) -> Option<OsString>) -> Result<LoadedConfig> {
    let dot = cwd.join(".mudroom.toml");
    let plain = cwd.join("mudroom.toml");
    if let Some(raw) = try_read_optional(&dot)? {
        let cfg = parse_at(&dot, &raw)?;
        let mut warnings = Vec::new();
        if std::fs::symlink_metadata(&plain).is_ok() {
            warnings.push(
                "both ./.mudroom.toml and ./mudroom.toml exist; using ./.mudroom.toml".into(),
            );
        }
        return Ok(LoadedConfig {
            config: cfg,
            path: Some(dot),
            source: ConfigSource::CwdDot,
            warnings,
        });
    }
    if let Some(raw) = try_read_optional(&plain)? {
        let cfg = parse_at(&plain, &raw)?;
        return Ok(LoadedConfig {
            config: cfg,
            path: Some(plain),
            source: ConfigSource::Cwd,
            warnings: Vec::new(),
        });
    }

    if let Some(xdg_path) = xdg_config_path(env)
        && let Some(raw) = try_read_optional(&xdg_path)?
    {
        let cfg = parse_at(&xdg_path, &raw)?;
        return Ok(LoadedConfig {
            config: cfg,
            path: Some(xdg_path),
            source: ConfigSource::Xdg,
            warnings: Vec::new(),
        });
    }

    Ok(LoadedConfig {
        config: MudroomConfig::default(),
        path: None,
        source: ConfigSource::Default,
        warnings: Vec::new(),
    })
}

fn is_os_blank(s: &OsString) -> bool {
    s.is_empty() || s.to_str().is_some_and(|t| t.trim().is_empty())
}

fn xdg_config_path(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(xdg) = env("XDG_CONFIG_HOME").filter(|s| !is_os_blank(s)) {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Some(p.join("mudroom").join("config.toml"));
        }
    }
    let home = env("HOME").filter(|s| !is_os_blank(s))?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("mudroom")
            .join("config.toml"),
    )
}

fn read_parse_required(path: &Path) -> Result<MudroomConfig> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    parse_at(path, &raw)
}

fn try_read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                return Err(anyhow!(
                    "read config {}: dangling or unreadable symlink",
                    path.display()
                ));
            }
            Ok(None)
        }
        Err(e) => Err(anyhow!("read config {}: {e}", path.display())),
    }
}

fn parse_at(path: &Path, raw: &str) -> Result<MudroomConfig> {
    MudroomConfig::from_toml_str(raw).map_err(|e| anyhow!("load config {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(*v)))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn precedence_cli_over_env_over_dot_over_plain_over_xdg() {
        let dir = TempDir::new().unwrap();
        let cwd = dir.path().join("cwd");
        let xdg = dir.path().join("xdg");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(xdg.join("mudroom")).unwrap();

        let cli_p = dir.path().join("cli.toml");
        let env_p = dir.path().join("env.toml");
        let dot_p = cwd.join(".mudroom.toml");
        let plain_p = cwd.join("mudroom.toml");
        let xdg_p = xdg.join("mudroom/config.toml");

        std::fs::write(&cli_p, "[cloud.s3]\nregion = \"eu-west-1\"\n").unwrap();
        std::fs::write(&env_p, "[cloud.s3]\nregion = \"ap-south-1\"\n").unwrap();
        std::fs::write(&dot_p, "[cloud.s3]\nregion = \"us-west-2\"\n").unwrap();
        std::fs::write(&plain_p, "[cloud.s3]\nregion = \"us-west-1\"\n").unwrap();
        std::fs::write(&xdg_p, "[cloud.s3]\nregion = \"ca-central-1\"\n").unwrap();

        let env_with_all = env_from(&[
            ("MUDROOM_CONFIG", env_p.to_str().unwrap()),
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ]);

        // 1. --no-config skips everything.
        let r = resolve_and_load_with(
            &ConfigArgs {
                config: None,
                no_config: true,
            },
            &cwd,
            &env_with_all,
        )
        .unwrap();
        assert_eq!(r.source, ConfigSource::Disabled);
        assert_eq!(r.path, None);
        assert_eq!(r.config.cloud.s3.region, "us-east-1");

        // 2. --config wins over $MUDROOM_CONFIG and cwd.
        let r = resolve_and_load_with(
            &ConfigArgs {
                config: Some(cli_p.clone()),
                no_config: false,
            },
            &cwd,
            &env_with_all,
        )
        .unwrap();
        assert_eq!(r.source, ConfigSource::Cli);
        assert_eq!(r.path, Some(cli_p));
        assert_eq!(r.config.cloud.s3.region, "eu-west-1");

        // 3. $MUDROOM_CONFIG wins over cwd and XDG.
        let r = resolve_and_load_with(&ConfigArgs::default(), &cwd, &env_with_all).unwrap();
        assert_eq!(r.source, ConfigSource::Env);
        assert_eq!(r.path, Some(env_p));
        assert_eq!(r.config.cloud.s3.region, "ap-south-1");

        // 4. ./.mudroom.toml wins over ./mudroom.toml and emits warning.
        let env_xdg = env_from(&[("XDG_CONFIG_HOME", xdg.to_str().unwrap())]);
        let r = resolve_and_load_with(&ConfigArgs::default(), &cwd, &env_xdg).unwrap();
        assert_eq!(r.source, ConfigSource::CwdDot);
        assert_eq!(r.path, Some(dot_p.clone()));
        assert_eq!(r.config.cloud.s3.region, "us-west-2");
        assert_eq!(r.warnings.len(), 1);

        // 5. ./mudroom.toml wins over XDG when .mudroom.toml absent.
        std::fs::remove_file(&dot_p).unwrap();
        let r = resolve_and_load_with(&ConfigArgs::default(), &cwd, &env_xdg).unwrap();
        assert_eq!(r.source, ConfigSource::Cwd);
        assert_eq!(r.path, Some(plain_p.clone()));
        assert_eq!(r.config.cloud.s3.region, "us-west-1");

        // 6. XDG config wins when cwd configs absent.
        std::fs::remove_file(&plain_p).unwrap();
        let r = resolve_and_load_with(&ConfigArgs::default(), &cwd, &env_xdg).unwrap();
        assert_eq!(r.source, ConfigSource::Xdg);
        assert_eq!(r.path, Some(xdg_p.clone()));
        assert_eq!(r.config.cloud.s3.region, "ca-central-1");

        // 7. Default when none exist.
        std::fs::remove_file(&xdg_p).unwrap();
        let r = resolve_and_load_with(&ConfigArgs::default(), &cwd, &env_xdg).unwrap();
        assert_eq!(r.source, ConfigSource::Default);
        assert_eq!(r.path, None);
        assert_eq!(r.config.cloud.s3.region, "us-east-1");
    }

    #[test]
    fn missing_env_config_and_invalid_discovered_toml_fail_closed() {
        let dir = TempDir::new().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            cwd.join(".mudroom.toml"),
            "[cloud.s3]\nregion = \"us-west-2\"\n",
        )
        .unwrap();

        let missing = dir.path().join("nonexistent.toml");
        let env_missing = env_from(&[("MUDROOM_CONFIG", missing.to_str().unwrap())]);
        let err = resolve_and_load_with(&ConfigArgs::default(), &cwd, &env_missing).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("nonexistent.toml"), "{msg}");

        // Invalid TOML in discovered .mudroom.toml must fail closed with its path.
        let dot_p = cwd.join(".mudroom.toml");
        std::fs::write(&dot_p, "unknown_top_key = 123\n").unwrap();
        let empty_env = env_from(&[("HOME", dir.path().to_str().unwrap())]);
        let err = resolve_and_load_with(&ConfigArgs::default(), &cwd, &empty_env).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(".mudroom.toml"), "{msg}");
    }
}
