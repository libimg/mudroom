use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use clap::Args;
use mudroom_core::{
    AzureConfig, BoxConfig, CloudConfig, DropboxConfig, EndpointScheme, EndpointUri, GDriveConfig,
    GcsConfig, MudroomConfig, NasConfig, OAuth2EnvConfig, OneDriveConfig, S3Config, SftpConfig,
    SmbConfig, validate_env_name,
};
use mudroom_transport::cloud::auth::{AzureAuth, OAuth2Defaults};
use mudroom_transport::cloud::{
    azure::AZURE_OAUTH_DEFAULTS, box_drive::BOX_OAUTH_DEFAULTS, dropbox::DROPBOX_OAUTH_DEFAULTS,
    gcs::GCS_OAUTH_DEFAULTS, gdrive::GDRIVE_OAUTH_DEFAULTS, onedrive::ONEDRIVE_OAUTH_DEFAULTS,
};
use mudroom_transport::{HttpConfig, HttpUploadMode, open_source_with};
use serde::Serialize;

use crate::config::{ConfigArgs, load_cfg};
use crate::style::{Spinner, Theme};
use crate::{CloudArgs, NasArgs, check_azure_accounts, emit, parse_uri};

const DOCTOR_EXAMPLES: &str = "\
Examples:
  mud doctor
  mud doctor --json
  mud doctor --no-config file:///path/to/card sftp://alice@nas.local/photos
  MUDROOM_CONFIG=/etc/mudroom/prod.toml mud doctor s3://archive-bucket --json";

#[derive(Args)]
#[command(after_help = DOCTOR_EXAMPLES)]
pub(crate) struct DoctorArgs {
    /// Optional endpoint URIs (or local paths) to probe in read-only mode.
    uris: Vec<String>,
    #[command(flatten)]
    cfg: ConfigArgs,
    #[arg(long, default_value = "put")]
    upload_mode: HttpUploadMode,
    #[arg(long)]
    webdav_mkcol: bool,
    #[arg(long)]
    bearer_token_env: Option<String>,
    #[command(flatten)]
    nas: NasArgs,
    #[command(flatten)]
    cloud: Box<CloudArgs>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EnvVarStatus {
    Set,
    Empty,
    Unset,
}

impl EnvVarStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Empty => "empty",
            Self::Unset => "unset",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EnvVarReport {
    pub name: String,
    pub status: EnvVarStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProviderStatus {
    Configured,
    Anonymous,
    Unconfigured,
    Misconfigured,
}

impl ProviderStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Configured => "configured",
            Self::Anonymous => "anonymous",
            Self::Unconfigured => "unconfigured",
            Self::Misconfigured => "misconfigured",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProviderEnvReport {
    pub provider: &'static str,
    pub status: ProviderStatus,
    pub auth_mode: Option<&'static str>,
    pub detail: Option<String>,
    pub vars: Vec<EnvVarReport>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct EndpointReport {
    pub uri: String,
    pub scheme: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub detail: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorReport {
    pub ok: bool,
    pub config_path: Option<PathBuf>,
    pub config_source: &'static str,
    pub schema_version: u32,
    pub warnings: Vec<String>,
    pub env: Vec<ProviderEnvReport>,
    pub endpoints: Vec<EndpointReport>,
}

#[derive(Clone)]
pub(crate) struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    pub(crate) fn from_config(
        cfg: &MudroomConfig,
        bearer_token_env: Option<&str>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        Self::from_parts(&cfg.cloud, &cfg.nas, bearer_token_env, &[], env)
    }

    pub(crate) fn from_parts(
        cloud: &CloudConfig,
        nas: &NasConfig,
        bearer_token_env: Option<&str>,
        extra_env_names: &[&str],
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let mut names = BTreeSet::<String>::new();
        if let Some(v) = bearer_token_env {
            names.insert(v.to_owned());
        }
        for &n in extra_env_names {
            names.insert(n.to_owned());
        }
        names.insert(cloud.s3.access_key_env.clone());
        names.insert(cloud.s3.secret_key_env.clone());
        names.insert(cloud.s3.session_token_env.clone());
        names.insert(cloud.azure.token_env.clone());
        names.insert(cloud.azure.sas_env.clone());
        names.insert(cloud.azure.account_key_env.clone());

        let mut add_oauth = |tok: &str, oauth: &OAuth2EnvConfig, def: OAuth2Defaults| {
            names.insert(tok.to_owned());
            names.insert(
                oauth
                    .client_id_env
                    .clone()
                    .unwrap_or_else(|| def.client_id_env.to_owned()),
            );
            names.insert(
                oauth
                    .client_secret_env
                    .clone()
                    .unwrap_or_else(|| def.client_secret_env.to_owned()),
            );
            names.insert(
                oauth
                    .refresh_token_env
                    .clone()
                    .unwrap_or_else(|| def.refresh_token_env.to_owned()),
            );
        };
        add_oauth(&cloud.gcs.token_env, &cloud.gcs.oauth, GCS_OAUTH_DEFAULTS);
        add_oauth(
            &cloud.azure.token_env,
            &cloud.azure.oauth,
            AZURE_OAUTH_DEFAULTS,
        );
        add_oauth(
            &cloud.gdrive.token_env,
            &cloud.gdrive.oauth,
            GDRIVE_OAUTH_DEFAULTS,
        );
        add_oauth(
            &cloud.dropbox.token_env,
            &cloud.dropbox.oauth,
            DROPBOX_OAUTH_DEFAULTS,
        );
        add_oauth(
            &cloud.box_drive.token_env,
            &cloud.box_drive.oauth,
            BOX_OAUTH_DEFAULTS,
        );
        add_oauth(
            &cloud.onedrive.token_env,
            &cloud.onedrive.oauth,
            ONEDRIVE_OAUTH_DEFAULTS,
        );
        if let Some(v) = &nas.sftp.password_env {
            names.insert(v.clone());
        }
        if let Some(v) = &nas.sftp.key_passphrase_env {
            names.insert(v.clone());
        }
        if let Some(v) = &nas.smb.password_env {
            names.insert(v.clone());
        }

        let mut secrets = BTreeSet::new();
        for n in names {
            if let Some(raw) = env(&n) {
                let trimmed = raw.trim();
                // Skip <5-char literals to avoid mangling common English error substrings;
                // short secrets still get caught by structural header/query/userinfo patterns.
                if raw.len() >= 5 {
                    secrets.insert(raw.clone());
                }
                if trimmed.len() >= 5 {
                    secrets.insert(trimmed.to_owned());
                }
                if n == cloud.azure.sas_env
                    && let Some(stripped) = trimmed.strip_prefix('?')
                    && stripped.len() >= 5
                {
                    secrets.insert(stripped.to_owned());
                }
            }
        }
        let mut sorted: Vec<String> = secrets.into_iter().collect();
        sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Self { secrets: sorted }
    }

    pub(crate) fn merge(mut self, other: Self) -> Self {
        let mut set: BTreeSet<String> = self.secrets.into_iter().collect();
        set.extend(other.secrets);
        let mut sorted: Vec<String> = set.into_iter().collect();
        sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
        self.secrets = sorted;
        self
    }

    pub(crate) fn scrub(&self, input: &str) -> String {
        let mut out = input.to_owned();
        for sec in &self.secrets {
            if out.contains(sec) {
                out = out.replace(sec, "[REDACTED]");
            }
        }
        scrub_auth_patterns(&out)
    }
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len())
        .enumerate()
        .position(|(i, w)| w.eq_ignore_ascii_case(n) && haystack.is_char_boundary(i))
}

fn scrub_auth_patterns(input: &str) -> String {
    let mut out = input.to_owned();
    for hdr in [
        "authorization:",
        "proxy-authorization:",
        "x-amz-security-token:",
    ] {
        out = mask_header_ci(&out, hdr);
    }
    for prefix in ["bearer ", "basic ", "sharedkey "] {
        out = mask_after_prefix_ci(&out, prefix, |c| {
            c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']')
        });
    }
    for key in [
        "sig=",
        "signature=",
        "access_token=",
        "refresh_token=",
        "client_secret=",
        "password=",
        "token=",
        "x-amz-security-token=",
        "x-amz-signature=",
        "x-amz-credential=",
        "x-goog-signature=",
    ] {
        out = mask_after_prefix_ci(&out, key, |c| {
            c.is_whitespace() || matches!(c, '&' | '"' | '\'' | '#' | ')' | ']')
        });
    }
    scrub_userinfo(&out)
}

fn mask_header_ci(input: &str, header: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = find_ascii_ci(rest, header) {
        let mut split = idx + header.len();
        while let Some(b) = rest.as_bytes().get(split)
            && matches!(*b, b' ' | b'\t')
        {
            split += 1;
        }
        out.push_str(&rest[..split]);
        let after = &rest[split..];
        let end = after.find(['\r', '\n', '"', '\'']).unwrap_or(after.len());
        if end > 0 {
            out.push_str("[REDACTED]");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn scrub_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(scheme_end) = rest.find("://") {
        let scheme = rest[..scheme_end]
            .rsplit(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '['))
            .next()
            .unwrap_or("");
        let auth_start = scheme_end + 3;
        out.push_str(&rest[..auth_start]);
        let after = &rest[auth_start..];
        let host_end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\''))
            .unwrap_or(after.len());
        let authority = &after[..host_end];
        if let Some((userinfo, host)) = authority.rsplit_once('@') {
            if let Some((user, _)) = userinfo.split_once(':') {
                out.push_str(user);
                out.push_str(":[REDACTED]@");
            } else if scheme.eq_ignore_ascii_case("sftp") || scheme.eq_ignore_ascii_case("smb") {
                out.push_str(userinfo);
                out.push('@');
            } else {
                out.push_str("[REDACTED]@");
            }
            out.push_str(host);
        } else {
            out.push_str(authority);
        }
        rest = &after[host_end..];
    }
    out.push_str(rest);
    out
}

fn mask_after_prefix_ci(input: &str, prefix: &str, is_delim: fn(char) -> bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = find_ascii_ci(rest, prefix) {
        let split = idx + prefix.len();
        out.push_str(&rest[..split]);
        let after = &rest[split..];
        let end = after.find(is_delim).unwrap_or(after.len());
        if end > 0 {
            out.push_str("[REDACTED]");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn cmd_doctor(a: DoctorArgs, j: bool) -> Result<()> {
    let loaded = load_cfg(&a.cfg)?;
    let mut cfg = loaded.config;
    if let Some(v) = &a.bearer_token_env {
        validate_env_name(v)?;
    }
    a.nas.apply(&mut cfg.nas);
    a.cloud.apply(&mut cfg.cloud)?;
    cfg.validate()?;

    let env_get = |k: &str| std::env::var(k).ok();
    let redactor = Redactor::from_config(&cfg, a.bearer_token_env.as_deref(), &env_get);

    let sp = Spinner::start_if(!j, "Running read-only diagnostics...");
    let res = run_doctor(
        &a,
        &cfg,
        loaded.path.as_deref(),
        loaded.source.as_str(),
        loaded.warnings,
        &redactor,
        &env_get,
    );
    sp.finish_clear();
    match res {
        Ok(report) => {
            let ok = report.ok;
            emit(j, &report, || print_text_report(&report))?;
            if !ok {
                let fail_eps = report.endpoints.iter().filter(|e| !e.ok).count();
                let fail_envs = report
                    .env
                    .iter()
                    .filter(|p| p.status == ProviderStatus::Misconfigured)
                    .count();
                bail!(
                    "doctor checks failed (endpoints_failed={fail_eps}, env_misconfigured={fail_envs})"
                );
            }
            Ok(())
        }
        Err(e) => Err(anyhow!("{}", redactor.scrub(&format!("{e:#}")))),
    }
}

fn run_doctor(
    a: &DoctorArgs,
    cfg: &MudroomConfig,
    config_path: Option<&Path>,
    config_source: &'static str,
    warnings: Vec<String>,
    redactor: &Redactor,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<DoctorReport> {
    let parsed_uris: Vec<(String, std::result::Result<EndpointUri, String>)> = a
        .uris
        .iter()
        .map(|raw| {
            let safe_raw = redactor.scrub(raw);
            let res = parse_uri(raw).map_err(|e| redactor.scrub(&format!("{e:#}")));
            (safe_raw, res)
        })
        .collect();

    let valid_uris: Vec<EndpointUri> = parsed_uris
        .iter()
        .filter_map(|(_, r)| r.as_ref().ok().cloned())
        .collect();

    let mut global_warnings = warnings
        .into_iter()
        .map(|w| redactor.scrub(&w))
        .collect::<Vec<_>>();

    let http_iso = check_http_isolation(a.bearer_token_env.as_deref(), &valid_uris)
        .map_err(|e| redactor.scrub(&format!("{e:#}")));
    let az_iso = check_azure_accounts_all(&cfg.cloud.azure, &valid_uris)
        .map_err(|e| redactor.scrub(&format!("{e:#}")));
    let sftp_iso = check_nas_isolation(
        EndpointScheme::Sftp,
        "SFTP",
        "sftp-password-env",
        cfg.nas.sftp.password_env.as_deref(),
        &valid_uris,
    )
    .map_err(|e| redactor.scrub(&format!("{e:#}")));
    let smb_iso = check_nas_isolation(
        EndpointScheme::Smb,
        "SMB",
        "smb-password-env",
        cfg.nas.smb.password_env.as_deref(),
        &valid_uris,
    )
    .map_err(|e| redactor.scrub(&format!("{e:#}")));

    for res in [&http_iso, &az_iso, &sftp_iso, &smb_iso] {
        if let Err(msg) = res {
            global_warnings.push(msg.clone());
        }
    }

    let env_reports = audit_providers(
        cfg,
        a.bearer_token_env.as_deref(),
        &valid_uris,
        redactor,
        env,
    );

    let hc = HttpConfig {
        upload_mode: a.upload_mode,
        webdav_mkcol: a.webdav_mkcol,
        bearer_token_env: a.bearer_token_env.clone(),
        ..Default::default()
    };

    let mut endpoint_reports = Vec::with_capacity(parsed_uris.len());
    for (raw, parsed) in parsed_uris {
        let t0 = Instant::now();
        let rep = match parsed {
            Err(err) => EndpointReport {
                uri: raw,
                scheme: "invalid".into(),
                ok: false,
                latency_ms: t0.elapsed().as_millis() as u64,
                detail: None,
                error: Some(err),
            },
            Ok(uri) => {
                let scheme = format!("{:?}", uri.scheme()).to_ascii_lowercase();
                let uri_str = redactor.scrub(uri.as_str());
                let probe_res = match uri.scheme() {
                    EndpointScheme::Http | EndpointScheme::Https if http_iso.is_err() => {
                        Err(anyhow!("{}", http_iso.as_ref().unwrap_err()))
                    }
                    EndpointScheme::Az if az_iso.is_err() => {
                        Err(anyhow!("{}", az_iso.as_ref().unwrap_err()))
                    }
                    EndpointScheme::Sftp if sftp_iso.is_err() => {
                        Err(anyhow!("{}", sftp_iso.as_ref().unwrap_err()))
                    }
                    EndpointScheme::Smb if smb_iso.is_err() => {
                        Err(anyhow!("{}", smb_iso.as_ref().unwrap_err()))
                    }
                    _ => open_source_with(&uri, &hc, &cfg.cloud, &cfg.nas)
                        .and_then(|ep| ep.probe())
                        .map_err(anyhow::Error::from),
                };
                let latency_ms = t0.elapsed().as_millis() as u64;
                match probe_res {
                    Ok(()) => EndpointReport {
                        uri: uri_str,
                        scheme,
                        ok: true,
                        latency_ms,
                        detail: Some("read-only probe ok".into()),
                        error: None,
                    },
                    Err(e) => EndpointReport {
                        uri: uri_str,
                        scheme,
                        ok: false,
                        latency_ms,
                        detail: None,
                        error: Some(redactor.scrub(&format!("{e:#}"))),
                    },
                }
            }
        };
        endpoint_reports.push(rep);
    }

    let env_ok = if a.uris.is_empty() {
        env_reports
            .iter()
            .all(|p| p.status != ProviderStatus::Misconfigured)
    } else {
        let mut active = BTreeSet::new();
        for u in &valid_uris {
            if let Some(p) = scheme_provider(u.scheme()) {
                active.insert(p);
            }
        }
        if a.bearer_token_env.is_some() {
            active.insert("http");
        }
        if cfg.nas.sftp.key_path.is_some()
            || cfg.nas.sftp.known_hosts_path.is_some()
            || cfg.nas.sftp.password_env.is_some()
            || cfg.nas.sftp.key_passphrase_env.is_some()
        {
            active.insert("sftp");
        }
        if cfg.nas.smb.password_env.is_some() {
            active.insert("smb");
        }
        env_reports
            .iter()
            .filter(|p| active.contains(p.provider))
            .all(|p| p.status != ProviderStatus::Misconfigured)
    };
    let ok = endpoint_reports.iter().all(|e| e.ok) && env_ok;

    Ok(DoctorReport {
        ok,
        config_path: config_path.map(Path::to_path_buf),
        config_source,
        schema_version: cfg.schema_version,
        warnings: global_warnings,
        env: env_reports,
        endpoints: endpoint_reports,
    })
}

fn check_http_isolation(bearer_token_env: Option<&str>, uris: &[EndpointUri]) -> Result<()> {
    if bearer_token_env.is_none() {
        return Ok(());
    }
    let origins: BTreeSet<_> = uris.iter().filter_map(EndpointUri::http_origin).collect();
    if origins.len() > 1 {
        bail!("refusing --bearer-token-env across distinct HTTP origins");
    }
    Ok(())
}

fn check_azure_accounts_all(az: &AzureConfig, uris: &[EndpointUri]) -> Result<()> {
    let Some((first, rest)) = uris.split_first() else {
        return Ok(());
    };
    check_azure_accounts(az, first, rest)
}

fn check_nas_isolation(
    scheme: EndpointScheme,
    label: &str,
    flag: &str,
    password_env: Option<&str>,
    uris: &[EndpointUri],
) -> Result<()> {
    if password_env.is_none() {
        return Ok(());
    }
    let origins: BTreeSet<_> = uris
        .iter()
        .filter_map(EndpointUri::nas_origin)
        .filter(|o| o.0 == scheme)
        .collect();
    if origins.len() > 1 {
        bail!("refusing --{flag} across distinct {label} origins");
    }
    Ok(())
}

const fn scheme_provider(s: EndpointScheme) -> Option<&'static str> {
    match s {
        EndpointScheme::Http | EndpointScheme::Https => Some("http"),
        EndpointScheme::S3 => Some("s3"),
        EndpointScheme::Gs => Some("gcs"),
        EndpointScheme::Az => Some("azure"),
        EndpointScheme::Gdrive => Some("gdrive"),
        EndpointScheme::Dropbox => Some("dropbox"),
        EndpointScheme::Box => Some("box"),
        EndpointScheme::OneDrive => Some("onedrive"),
        EndpointScheme::Sftp => Some("sftp"),
        EndpointScheme::Smb => Some("smb"),
        EndpointScheme::File => None,
    }
}

fn var_report(name: &str, env: &dyn Fn(&str) -> Option<String>) -> EnvVarReport {
    let status = match env(name) {
        None => EnvVarStatus::Unset,
        Some(v) if v.trim().is_empty() => EnvVarStatus::Empty,
        Some(_) => EnvVarStatus::Set,
    };
    EnvVarReport {
        name: name.to_owned(),
        status,
    }
}

pub(crate) fn audit_providers(
    cfg: &MudroomConfig,
    bearer_token_env: Option<&str>,
    uris: &[EndpointUri],
    redactor: &Redactor,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<ProviderEnvReport> {
    let mut out = Vec::new();
    let has_http = uris.iter().any(|u| u.scheme().is_http());
    if bearer_token_env.is_some() || has_http {
        out.push(audit_http(bearer_token_env, env));
    }
    out.push(audit_s3(&cfg.cloud.s3, env));
    out.push(audit_gcs(&cfg.cloud.gcs, env));
    out.push(audit_azure(&cfg.cloud.azure, redactor, env));
    out.push(audit_gdrive(&cfg.cloud.gdrive, env));
    out.push(audit_dropbox(&cfg.cloud.dropbox, env));
    out.push(audit_box(&cfg.cloud.box_drive, env));
    out.push(audit_onedrive(&cfg.cloud.onedrive, env));
    out.push(audit_sftp(&cfg.nas.sftp, env));
    out.push(audit_smb(&cfg.nas.smb, env));
    out
}

fn audit_http(
    bearer_token_env: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> ProviderEnvReport {
    match bearer_token_env {
        Some(var) => {
            let r = var_report(var, env);
            let (status, detail) = if r.status == EnvVarStatus::Set {
                (ProviderStatus::Configured, None)
            } else {
                (
                    ProviderStatus::Misconfigured,
                    Some(format!("bearer token env '{var}' is {}", r.status.as_str())),
                )
            };
            ProviderEnvReport {
                provider: "http",
                status,
                auth_mode: Some("bearer"),
                detail,
                vars: vec![r],
            }
        }
        None => ProviderEnvReport {
            provider: "http",
            status: ProviderStatus::Anonymous,
            auth_mode: Some("anonymous"),
            detail: None,
            vars: Vec::new(),
        },
    }
}

fn audit_s3(c: &S3Config, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    let ak = var_report(&c.access_key_env, env);
    let sk = var_report(&c.secret_key_env, env);
    let st = var_report(&c.session_token_env, env);
    let vars = vec![ak.clone(), sk.clone(), st.clone()];
    if c.anonymous {
        return ProviderEnvReport {
            provider: "s3",
            status: ProviderStatus::Anonymous,
            auth_mode: Some("anonymous"),
            detail: None,
            vars,
        };
    }
    if ak.status == EnvVarStatus::Set && sk.status == EnvVarStatus::Set {
        return ProviderEnvReport {
            provider: "s3",
            status: ProviderStatus::Configured,
            auth_mode: Some("sigv4"),
            detail: None,
            vars,
        };
    }
    let any_touched = [ak.status, sk.status, st.status]
        .into_iter()
        .any(|s| s != EnvVarStatus::Unset);
    if any_touched {
        return ProviderEnvReport {
            provider: "s3",
            status: ProviderStatus::Misconfigured,
            auth_mode: Some("sigv4"),
            detail: Some(format!(
                "incomplete SigV4 credentials: '{}' and '{}' must both be set",
                c.access_key_env, c.secret_key_env
            )),
            vars,
        };
    }
    ProviderEnvReport {
        provider: "s3",
        status: ProviderStatus::Unconfigured,
        auth_mode: None,
        detail: None,
        vars,
    }
}

fn audit_bearer_oauth(
    provider: &'static str,
    token_env: &str,
    oauth: &OAuth2EnvConfig,
    def: OAuth2Defaults,
    extra_token_url_env: Option<&str>,
    anonymous: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> ProviderEnvReport {
    let tok = var_report(token_env, env);
    let id_name = oauth.client_id_env.as_deref().unwrap_or(def.client_id_env);
    let sc_name = oauth
        .client_secret_env
        .as_deref()
        .unwrap_or(def.client_secret_env);
    let rt_name = oauth
        .refresh_token_env
        .as_deref()
        .unwrap_or(def.refresh_token_env);
    let cid = var_report(id_name, env);
    let csec = var_report(sc_name, env);
    let rt = var_report(rt_name, env);
    let vars = vec![tok.clone(), cid.clone(), csec.clone(), rt.clone()];

    if anonymous {
        return ProviderEnvReport {
            provider,
            status: ProviderStatus::Anonymous,
            auth_mode: Some("anonymous"),
            detail: None,
            vars,
        };
    }
    if tok.status == EnvVarStatus::Set {
        return ProviderEnvReport {
            provider,
            status: ProviderStatus::Configured,
            auth_mode: Some("bearer"),
            detail: None,
            vars,
        };
    }
    if rt.status == EnvVarStatus::Set {
        let has_token_url = oauth.token_url.is_some()
            || def.token_url.is_some()
            || extra_token_url_env
                .and_then(env)
                .is_some_and(|s| !s.trim().is_empty());
        if cid.status == EnvVarStatus::Set && csec.status == EnvVarStatus::Set && has_token_url {
            return ProviderEnvReport {
                provider,
                status: ProviderStatus::Configured,
                auth_mode: Some("oauth2_refresh"),
                detail: None,
                vars,
            };
        }
        let mut missing = Vec::new();
        if cid.status != EnvVarStatus::Set {
            missing.push(id_name.to_owned());
        }
        if csec.status != EnvVarStatus::Set {
            missing.push(sc_name.to_owned());
        }
        if !has_token_url {
            missing.push("oauth.token_url".into());
        }
        return ProviderEnvReport {
            provider,
            status: ProviderStatus::Misconfigured,
            auth_mode: Some("oauth2_refresh"),
            detail: Some(format!(
                "incomplete OAuth2 refresh config (missing: {})",
                missing.join(", ")
            )),
            vars,
        };
    }
    if tok.status == EnvVarStatus::Empty || rt.status == EnvVarStatus::Empty {
        return ProviderEnvReport {
            provider,
            status: ProviderStatus::Misconfigured,
            auth_mode: None,
            detail: Some("auth env var is set but empty".into()),
            vars,
        };
    }
    ProviderEnvReport {
        provider,
        status: ProviderStatus::Unconfigured,
        auth_mode: None,
        detail: None,
        vars,
    }
}

fn audit_gcs(c: &GcsConfig, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    audit_bearer_oauth(
        "gcs",
        &c.token_env,
        &c.oauth,
        GCS_OAUTH_DEFAULTS,
        None,
        c.anonymous,
        env,
    )
}

fn audit_azure(
    c: &AzureConfig,
    redactor: &Redactor,
    env: &dyn Fn(&str) -> Option<String>,
) -> ProviderEnvReport {
    let acct = var_report(&c.account_env, env);
    let mut base = audit_bearer_oauth(
        "azure",
        &c.token_env,
        &c.oauth,
        AZURE_OAUTH_DEFAULTS,
        None,
        c.anonymous,
        env,
    );
    let sas = var_report(&c.sas_env, env);
    let key = var_report(&c.account_key_env, env);
    base.vars.insert(0, acct);
    base.vars.push(sas.clone());
    base.vars.push(key.clone());

    if c.anonymous || base.status == ProviderStatus::Configured {
        return base;
    }
    if base.status == ProviderStatus::Misconfigured && base.auth_mode == Some("oauth2_refresh") {
        return base;
    }
    if sas.status == EnvVarStatus::Set
        && let Some(raw) = env(&c.sas_env)
    {
        return match AzureAuth::sas(&raw) {
            Ok(_) => ProviderEnvReport {
                provider: "azure",
                status: ProviderStatus::Configured,
                auth_mode: Some("sas"),
                detail: None,
                vars: base.vars,
            },
            Err(e) => ProviderEnvReport {
                provider: "azure",
                status: ProviderStatus::Misconfigured,
                auth_mode: Some("sas"),
                detail: Some(redactor.scrub(&format!("{e}"))),
                vars: base.vars,
            },
        };
    }
    if key.status == EnvVarStatus::Set
        && let Some(raw) = env(&c.account_key_env)
    {
        return match AzureAuth::shared_key("audit", &raw) {
            Ok(_) => ProviderEnvReport {
                provider: "azure",
                status: ProviderStatus::Configured,
                auth_mode: Some("shared_key"),
                detail: None,
                vars: base.vars,
            },
            Err(e) => ProviderEnvReport {
                provider: "azure",
                status: ProviderStatus::Misconfigured,
                auth_mode: Some("shared_key"),
                detail: Some(redactor.scrub(&format!("{e}"))),
                vars: base.vars,
            },
        };
    }
    if sas.status == EnvVarStatus::Empty || key.status == EnvVarStatus::Empty {
        return ProviderEnvReport {
            provider: "azure",
            status: ProviderStatus::Misconfigured,
            auth_mode: None,
            detail: Some("Azure auth env var is set but empty".into()),
            vars: base.vars,
        };
    }
    base
}

fn audit_gdrive(c: &GDriveConfig, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    audit_bearer_oauth(
        "gdrive",
        &c.token_env,
        &c.oauth,
        GDRIVE_OAUTH_DEFAULTS,
        Some("MUDROOM_GDRIVE_TOKEN_URL"),
        false,
        env,
    )
}

fn audit_dropbox(c: &DropboxConfig, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    audit_bearer_oauth(
        "dropbox",
        &c.token_env,
        &c.oauth,
        DROPBOX_OAUTH_DEFAULTS,
        Some("MUDROOM_DROPBOX_TOKEN_URL"),
        false,
        env,
    )
}

fn audit_box(c: &BoxConfig, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    audit_bearer_oauth(
        "box",
        &c.token_env,
        &c.oauth,
        BOX_OAUTH_DEFAULTS,
        Some("MUDROOM_BOX_TOKEN_URL"),
        false,
        env,
    )
}

fn audit_onedrive(c: &OneDriveConfig, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    audit_bearer_oauth(
        "onedrive",
        &c.token_env,
        &c.oauth,
        ONEDRIVE_OAUTH_DEFAULTS,
        Some("MUDROOM_ONEDRIVE_TOKEN_URL"),
        false,
        env,
    )
}

fn audit_sftp(c: &SftpConfig, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    let mut vars = Vec::new();
    let pw = c.password_env.as_deref().map(|v| var_report(v, env));
    let kp = c.key_passphrase_env.as_deref().map(|v| var_report(v, env));
    let agent = c.use_agent.then(|| var_report("SSH_AUTH_SOCK", env));
    if let Some(r) = &pw {
        vars.push(r.clone());
    }
    if let Some(r) = &kp {
        vars.push(r.clone());
    }
    if let Some(r) = &agent {
        vars.push(r.clone());
    }

    if let Some(p) = &c.key_path
        && !p.is_file()
    {
        return ProviderEnvReport {
            provider: "sftp",
            status: ProviderStatus::Misconfigured,
            auth_mode: Some("key"),
            detail: Some(format!(
                "SFTP key_path does not exist or is not a file: {}",
                p.display()
            )),
            vars,
        };
    }
    if let Some(kh) = &c.known_hosts_path
        && !kh.is_file()
    {
        return ProviderEnvReport {
            provider: "sftp",
            status: ProviderStatus::Misconfigured,
            auth_mode: None,
            detail: Some(format!(
                "SFTP known_hosts_path does not exist or is not a file: {}",
                kh.display()
            )),
            vars,
        };
    }
    if let Some(r) = &kp
        && r.status != EnvVarStatus::Set
    {
        return ProviderEnvReport {
            provider: "sftp",
            status: ProviderStatus::Misconfigured,
            auth_mode: Some("key"),
            detail: Some(format!(
                "SFTP key_passphrase_env '{}' is {}",
                r.name,
                r.status.as_str()
            )),
            vars,
        };
    }
    if let Some(r) = &pw
        && r.status != EnvVarStatus::Set
    {
        return ProviderEnvReport {
            provider: "sftp",
            status: ProviderStatus::Misconfigured,
            auth_mode: Some("password"),
            detail: Some(format!(
                "SFTP password_env '{}' is {}",
                r.name,
                r.status.as_str()
            )),
            vars,
        };
    }

    if c.key_path.is_some() {
        return ProviderEnvReport {
            provider: "sftp",
            status: ProviderStatus::Configured,
            auth_mode: Some("key"),
            detail: None,
            vars,
        };
    }
    if pw.as_ref().is_some_and(|r| r.status == EnvVarStatus::Set) {
        return ProviderEnvReport {
            provider: "sftp",
            status: ProviderStatus::Configured,
            auth_mode: Some("password"),
            detail: None,
            vars,
        };
    }
    if agent
        .as_ref()
        .is_some_and(|r| r.status == EnvVarStatus::Set)
    {
        return ProviderEnvReport {
            provider: "sftp",
            status: ProviderStatus::Configured,
            auth_mode: Some("agent"),
            detail: None,
            vars,
        };
    }
    ProviderEnvReport {
        provider: "sftp",
        status: ProviderStatus::Unconfigured,
        auth_mode: None,
        detail: None,
        vars,
    }
}

fn audit_smb(c: &SmbConfig, env: &dyn Fn(&str) -> Option<String>) -> ProviderEnvReport {
    let mut vars = Vec::new();
    let Some(v) = c.password_env.as_deref() else {
        return ProviderEnvReport {
            provider: "smb",
            status: ProviderStatus::Unconfigured,
            auth_mode: None,
            detail: None,
            vars,
        };
    };
    let r = var_report(v, env);
    vars.push(r.clone());
    if r.status == EnvVarStatus::Set {
        ProviderEnvReport {
            provider: "smb",
            status: ProviderStatus::Configured,
            auth_mode: Some("password"),
            detail: None,
            vars,
        }
    } else {
        ProviderEnvReport {
            provider: "smb",
            status: ProviderStatus::Misconfigured,
            auth_mode: Some("password"),
            detail: Some(format!("SMB password_env '{v}' is {}", r.status.as_str())),
            vars,
        }
    }
}

fn print_text_report(r: &DoctorReport) {
    let t = Theme::stdout();
    let g = t.glyphs();
    let cfg_p = r
        .config_path
        .as_ref()
        .map_or_else(|| "<none>".to_owned(), |p| p.display().to_string());
    if t.is_human() {
        let badge = if r.ok { Some("ready") } else { None };
        let status_mark = if r.ok { t.ok(g.ok) } else { t.err(g.err) };
        println!(
            "{} {status_mark} source={} path={} schema={}",
            t.header("mud doctor", badge),
            t.code(r.config_source),
            t.accent(&cfg_p),
            t.dim(&r.schema_version.to_string()),
        );
        for w in &r.warnings {
            println!("{}", t.warn_line(w));
        }
        println!("{}", t.bold("env:"));
        for p in &r.env {
            let padded_status = format!("{:<13}", p.status.as_str());
            let status_styled = match p.status {
                ProviderStatus::Configured => t.ok(&padded_status),
                ProviderStatus::Anonymous => t.accent(&padded_status),
                ProviderStatus::Unconfigured => t.dim(&padded_status),
                ProviderStatus::Misconfigured => t.err(&padded_status),
            };
            let mode = p
                .auth_mode
                .map_or_else(String::new, |m| format!(" auth={m}"));
            let vars: Vec<String> = p
                .vars
                .iter()
                .map(|v| format!("{}={}", v.name, v.status.as_str()))
                .collect();
            let detail = p
                .detail
                .as_deref()
                .map_or_else(String::new, |d| format!(" — {d}"));
            println!(
                "  {} {status_styled}{} ({}){}",
                t.bold(&format!("{:<9}", p.provider)),
                t.dim(&mode),
                t.dim(&vars.join(", ")),
                t.warn(&detail)
            );
        }
        if !r.endpoints.is_empty() {
            println!("{}", t.bold("endpoints:"));
            for e in &r.endpoints {
                if e.ok {
                    let d = e.detail.as_deref().unwrap_or("ok");
                    println!(
                        "  {} {}  {} ({}ms) {}",
                        t.ok(g.ok),
                        t.accent(&e.uri),
                        t.ok("ok"),
                        e.latency_ms,
                        t.dim(d)
                    );
                } else {
                    let err = e.error.as_deref().unwrap_or("failed");
                    println!(
                        "  {} {}  {} ({}ms) {}",
                        t.err(g.err),
                        t.accent(&e.uri),
                        t.err("FAIL"),
                        e.latency_ms,
                        t.err(err)
                    );
                }
            }
        }
    } else {
        println!(
            "config: ok source={} path={} schema={}",
            r.config_source, cfg_p, r.schema_version
        );
        for w in &r.warnings {
            println!("warning: {w}");
        }
        println!("env:");
        for p in &r.env {
            let mode = p
                .auth_mode
                .map_or_else(String::new, |m| format!(" auth={m}"));
            let vars: Vec<String> = p
                .vars
                .iter()
                .map(|v| format!("{}={}", v.name, v.status.as_str()))
                .collect();
            let detail = p
                .detail
                .as_deref()
                .map_or_else(String::new, |d| format!(" — {d}"));
            println!(
                "  {:<9} {:<13}{} ({}){}",
                p.provider,
                p.status.as_str(),
                mode,
                vars.join(", "),
                detail
            );
        }
        if !r.endpoints.is_empty() {
            println!("endpoints:");
            for e in &r.endpoints {
                if e.ok {
                    let d = e.detail.as_deref().unwrap_or("ok");
                    println!("  {}  ok ({}ms) {}", e.uri, e.latency_ms, d);
                } else {
                    let err = e.error.as_deref().unwrap_or("failed");
                    println!("  {}  FAIL ({}ms) {}", e.uri, e.latency_ms, err);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn redactor_scrubs_env_secrets_and_auth_patterns() {
        let mut cfg = MudroomConfig::default();
        cfg.nas.sftp.password_env = Some("MY_SFTP_PW".into());
        let env = env_from(&[
            ("AWS_SECRET_ACCESS_KEY", "SUPER_SECRET_SENTINEL_123"),
            ("MUDROOM_GDRIVE_TOKEN", "gd-tok-secret-999"),
            ("AZURE_STORAGE_SAS", "?sv=2023&sig=SAS_SENTINEL_XYZ"),
            ("MY_SFTP_PW", "sftp-pw-secret"),
        ]);
        let r = Redactor::from_config(&cfg, Some("HTTP_TOK"), &env);
        let msg = "POST https://alice:p@ssword@example.com/p?X-Amz-Security-Token=AMZ_STOK&X-Amz-Signature=AMZ_SIG&X-Goog-Signature=GOOG_SIG&SIG=ABC123&token=XYZ failed: \
                   Authorization: Basic dXNlcjpwYXNz\n\
                   Authorization: AWS4-HMAC-SHA256 Credential=AKIA_CRED, Signature=deadbeef_sig\n\
                   AUTHORIZATION:BEARER case-tok\n\
                   X-Amz-Security-Token: hdr_sec_tok\n\
                   sftp://alice@nas.local/photos \
                   env=SUPER_SECRET_SENTINEL_123 gd-tok-secret-999 \
                   sv=2023&sig=SAS_SENTINEL_XYZ sftp-pw-secret";
        let scrubbed = r.scrub(msg);
        for needle in [
            "SUPER_SECRET_SENTINEL_123",
            "gd-tok-secret-999",
            "sv=2023",
            "SAS_SENTINEL_XYZ",
            "sftp-pw-secret",
            "ABC123",
            "XYZ",
            "dXNlcjpwYXNz",
            "AKIA_CRED",
            "deadbeef_sig",
            "case-tok",
            "hdr_sec_tok",
            "AMZ_STOK",
            "AMZ_SIG",
            "GOOG_SIG",
            "p@ssword",
            "ssword",
        ] {
            assert!(!scrubbed.contains(needle), "leaked {needle} in {scrubbed}");
        }
        assert!(
            scrubbed.contains("sftp://alice@nas.local/photos"),
            "passwordless SFTP userinfo should stay readable: {scrubbed}"
        );
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[test]
    fn audit_azure_falls_through_empty_token_to_sas_and_key() {
        let cfg = MudroomConfig::default();
        let env = env_from(&[
            ("MUDROOM_AZURE_TOKEN", ""),
            ("AZURE_STORAGE_SAS", "sv=2023&sig=ok"),
        ]);
        let r = Redactor::from_config(&cfg, None, &env);
        let rep = audit_providers(&cfg, None, &[], &r, &env);
        let az = rep.iter().find(|p| p.provider == "azure").unwrap();
        assert_eq!(az.status, ProviderStatus::Configured);
        assert_eq!(az.auth_mode, Some("sas"));
    }

    #[test]
    fn audit_unconfigured_is_ok_partial_s3_is_misconfigured() {
        let cfg = MudroomConfig::default();
        let empty = env_from(&[]);
        let r_empty = Redactor::from_config(&cfg, None, &empty);
        let rep = audit_providers(&cfg, None, &[], &r_empty, &empty);
        assert!(rep.iter().all(|p| p.status == ProviderStatus::Unconfigured));

        let partial = env_from(&[("AWS_ACCESS_KEY_ID", "AKIA123456")]);
        let r_part = Redactor::from_config(&cfg, None, &partial);
        let rep2 = audit_providers(&cfg, None, &[], &r_part, &partial);
        let s3 = rep2.iter().find(|p| p.provider == "s3").unwrap();
        assert_eq!(s3.status, ProviderStatus::Misconfigured);
        let json = serde_json::to_string(&rep2).unwrap();
        assert!(!json.contains("AKIA123456"), "{json}");
    }
}
