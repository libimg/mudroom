use std::collections::BTreeSet;

use mudroom_core::{CloudConfig, EndpointScheme, EndpointUri, NasConfig, OAuth2EnvConfig};
use serde::{Deserialize, Serialize};

/// Role an endpoint plays in the current transfer route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointRole {
    Source,
    Destination,
}

/// Presence state of an environment variable binding (never stores raw secret values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvVarPresence {
    Set,
    Empty,
    Unset,
    UnknownRemote,
}

impl EnvVarPresence {
    pub const fn is_present(self) -> bool {
        matches!(self, Self::Set)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Set => "SET",
            Self::Empty => "EMPTY",
            Self::Unset => "UNSET",
            Self::UnknownRemote => "REMOTE",
        }
    }
}

/// Name + presence status for one configured environment variable binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVarStatus {
    pub name: String,
    pub presence: EnvVarPresence,
}

/// Readiness status for a single configured endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointHealthStatus {
    Ready,
    MissingEnv,
    InvalidUri,
    Warning,
}

/// Doctor health summary for a single source or destination endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorEndpointHealth {
    pub label: String,
    pub uri: String,
    pub scheme: Option<EndpointScheme>,
    pub role: EndpointRole,
    pub status: EndpointHealthStatus,
    pub detail: String,
    pub env_vars: Vec<EnvVarStatus>,
}

/// Aggregated Doctor summary across all configured endpoints (zero secret values).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorSummary {
    pub endpoints: Vec<DoctorEndpointHealth>,
    pub ready_count: usize,
    pub total_count: usize,
}

/// Request parameters used to compute [`DoctorSummary`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorRequest {
    pub source: String,
    pub destinations: Vec<String>,
    pub cloud: CloudConfig,
    pub nas: NasConfig,
    pub bearer_token_env: Option<String>,
}

#[derive(Clone, Copy)]
struct OAuthDefaultsSpec {
    has_default_token_url: bool,
    client_id_env: &'static str,
    client_secret_env: &'static str,
    refresh_token_env: &'static str,
}

const GCS_OAUTH_DEFAULTS: OAuthDefaultsSpec = OAuthDefaultsSpec {
    has_default_token_url: true,
    client_id_env: "MUDROOM_GCS_CLIENT_ID",
    client_secret_env: "MUDROOM_GCS_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_GCS_REFRESH_TOKEN",
};
const AZURE_OAUTH_DEFAULTS: OAuthDefaultsSpec = OAuthDefaultsSpec {
    has_default_token_url: false,
    client_id_env: "MUDROOM_AZURE_CLIENT_ID",
    client_secret_env: "MUDROOM_AZURE_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_AZURE_REFRESH_TOKEN",
};
const GDRIVE_OAUTH_DEFAULTS: OAuthDefaultsSpec = OAuthDefaultsSpec {
    has_default_token_url: true,
    client_id_env: "MUDROOM_GDRIVE_CLIENT_ID",
    client_secret_env: "MUDROOM_GDRIVE_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_GDRIVE_REFRESH_TOKEN",
};
const DROPBOX_OAUTH_DEFAULTS: OAuthDefaultsSpec = OAuthDefaultsSpec {
    has_default_token_url: true,
    client_id_env: "MUDROOM_DROPBOX_CLIENT_ID",
    client_secret_env: "MUDROOM_DROPBOX_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_DROPBOX_REFRESH_TOKEN",
};
const BOX_OAUTH_DEFAULTS: OAuthDefaultsSpec = OAuthDefaultsSpec {
    has_default_token_url: true,
    client_id_env: "MUDROOM_BOX_CLIENT_ID",
    client_secret_env: "MUDROOM_BOX_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_BOX_REFRESH_TOKEN",
};
const ONEDRIVE_OAUTH_DEFAULTS: OAuthDefaultsSpec = OAuthDefaultsSpec {
    has_default_token_url: true,
    client_id_env: "MUDROOM_ONEDRIVE_CLIENT_ID",
    client_secret_env: "MUDROOM_ONEDRIVE_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_ONEDRIVE_REFRESH_TOKEN",
};

fn oauth_defaults_for(scheme: EndpointScheme) -> Option<OAuthDefaultsSpec> {
    match scheme {
        EndpointScheme::Gs => Some(GCS_OAUTH_DEFAULTS),
        EndpointScheme::Az => Some(AZURE_OAUTH_DEFAULTS),
        EndpointScheme::Gdrive => Some(GDRIVE_OAUTH_DEFAULTS),
        EndpointScheme::Dropbox => Some(DROPBOX_OAUTH_DEFAULTS),
        EndpointScheme::Box => Some(BOX_OAUTH_DEFAULTS),
        EndpointScheme::OneDrive => Some(ONEDRIVE_OAUTH_DEFAULTS),
        _ => None,
    }
}

/// Scrubs any embedded `user:password@` secret from raw URI text before surfacing in UI state.
pub fn scrub_uri_userinfo_password(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return raw.to_owned();
    };
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(auth_end);
    let Some((userinfo, host)) = auth.rsplit_once('@') else {
        return raw.to_owned();
    };
    let Some((user, _secret)) = userinfo.split_once(':') else {
        return raw.to_owned();
    };
    format!("{scheme}://{user}:***@{host}{tail}")
}

/// Validates cross-origin credential isolation across source and destination endpoints
/// (matching `mudroom-cli`'s Azure account, NAS origin, and HTTP origin isolation guards).
pub fn check_endpoint_credential_isolation(
    source: &EndpointUri,
    destinations: &[EndpointUri],
    cloud: &CloudConfig,
    nas: &NasConfig,
    bearer_token_env: Option<&str>,
    has_env: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let all: Vec<&EndpointUri> = std::iter::once(source).chain(destinations.iter()).collect();

    if bearer_token_env.is_some() {
        let http_origins: BTreeSet<_> = all.iter().filter_map(|u| u.http_origin()).collect();
        if http_origins.len() > 1 {
            return Err("refusing bearer_token_env across distinct HTTP origins".to_owned());
        }
    }

    if !cloud.azure.anonymous {
        let az_accounts: BTreeSet<_> = all
            .iter()
            .filter(|u| u.scheme() == EndpointScheme::Az)
            .filter_map(|u| u.cloud_location().ok()?.account)
            .collect();
        if az_accounts.len() > 1 {
            let rt = cloud
                .azure
                .oauth
                .refresh_token_env
                .as_deref()
                .unwrap_or(AZURE_OAUTH_DEFAULTS.refresh_token_env);
            if !has_env(&cloud.azure.token_env) && !has_env(rt) {
                return Err(
                    "refusing shared Azure SAS/SharedKey credentials across distinct Azure accounts"
                        .to_owned(),
                );
            }
        }
    }

    for (scheme, label, pw_env) in [
        (
            EndpointScheme::Sftp,
            "SFTP",
            nas.sftp.password_env.as_deref(),
        ),
        (EndpointScheme::Smb, "SMB", nas.smb.password_env.as_deref()),
    ] {
        if pw_env.is_some() {
            let origins: BTreeSet<_> = all
                .iter()
                .filter_map(|u| u.nas_origin())
                .filter(|o| o.0 == scheme)
                .collect();
            if origins.len() > 1 {
                return Err(format!(
                    "refusing shared {label} password_env across distinct {label} origins"
                ));
            }
        }
    }

    Ok(())
}

/// Lists relevant environment variable names for `uri` without reading any values.
pub fn required_env_vars_for_uri(
    uri: &EndpointUri,
    cloud: &CloudConfig,
    nas: &NasConfig,
    bearer_token_env: Option<&str>,
) -> Vec<String> {
    let mut vars = Vec::new();
    match uri.scheme() {
        EndpointScheme::File => {}
        EndpointScheme::Http | EndpointScheme::Https => {
            if let Some(v) = bearer_token_env.filter(|s| !s.trim().is_empty()) {
                vars.push(v.to_owned());
            }
        }
        EndpointScheme::S3 => {
            if !cloud.s3.anonymous {
                vars.push(cloud.s3.access_key_env.clone());
                vars.push(cloud.s3.secret_key_env.clone());
                vars.push(cloud.s3.session_token_env.clone());
            }
        }
        EndpointScheme::Gs => {
            if !cloud.gcs.anonymous {
                vars.push(cloud.gcs.token_env.clone());
                push_oauth(&mut vars, &cloud.gcs.oauth, GCS_OAUTH_DEFAULTS);
            }
        }
        EndpointScheme::Az => {
            if !cloud.azure.anonymous {
                vars.push(cloud.azure.token_env.clone());
                vars.push(cloud.azure.sas_env.clone());
                vars.push(cloud.azure.account_key_env.clone());
                push_oauth(&mut vars, &cloud.azure.oauth, AZURE_OAUTH_DEFAULTS);
            }
        }
        EndpointScheme::Gdrive => {
            vars.push(cloud.gdrive.token_env.clone());
            push_oauth(&mut vars, &cloud.gdrive.oauth, GDRIVE_OAUTH_DEFAULTS);
        }
        EndpointScheme::Dropbox => {
            vars.push(cloud.dropbox.token_env.clone());
            push_oauth(&mut vars, &cloud.dropbox.oauth, DROPBOX_OAUTH_DEFAULTS);
        }
        EndpointScheme::Box => {
            vars.push(cloud.box_drive.token_env.clone());
            push_oauth(&mut vars, &cloud.box_drive.oauth, BOX_OAUTH_DEFAULTS);
        }
        EndpointScheme::OneDrive => {
            vars.push(cloud.onedrive.token_env.clone());
            push_oauth(&mut vars, &cloud.onedrive.oauth, ONEDRIVE_OAUTH_DEFAULTS);
        }
        EndpointScheme::Sftp => {
            if let Some(v) = &nas.sftp.password_env {
                vars.push(v.clone());
            }
            if let Some(v) = &nas.sftp.key_passphrase_env {
                vars.push(v.clone());
            }
        }
        EndpointScheme::Smb => {
            if let Some(v) = &nas.smb.password_env {
                vars.push(v.clone());
            }
        }
    }
    vars
}

fn push_oauth(vars: &mut Vec<String>, oauth: &OAuth2EnvConfig, def: OAuthDefaultsSpec) {
    for name in [
        oauth.client_id_env.as_deref().unwrap_or(def.client_id_env),
        oauth
            .client_secret_env
            .as_deref()
            .unwrap_or(def.client_secret_env),
        oauth
            .refresh_token_env
            .as_deref()
            .unwrap_or(def.refresh_token_env),
    ] {
        if !vars.iter().any(|existing| existing == name) {
            vars.push(name.to_owned());
        }
    }
}

/// Evaluates [`DoctorSummary`] using a pure env-presence callback (never reads values).
pub fn evaluate_doctor_with_lookup(
    req: &DoctorRequest,
    lookup: impl Fn(&str) -> EnvVarPresence,
) -> DoctorSummary {
    let mut endpoints = Vec::with_capacity(1 + req.destinations.len());
    endpoints.push(eval_one(
        "Source".to_owned(),
        &req.source,
        EndpointRole::Source,
        req,
        &lookup,
    ));
    for (idx, raw) in req.destinations.iter().enumerate() {
        endpoints.push(eval_one(
            format!("Dest {}", idx + 1),
            raw,
            EndpointRole::Destination,
            req,
            &lookup,
        ));
    }
    let total_count = endpoints.len();
    let ready_count = endpoints
        .iter()
        .filter(|e| e.status == EndpointHealthStatus::Ready)
        .count();
    DoctorSummary {
        endpoints,
        ready_count,
        total_count,
    }
}

fn eval_one(
    label: String,
    raw: &str,
    role: EndpointRole,
    req: &DoctorRequest,
    lookup: &impl Fn(&str) -> EnvVarPresence,
) -> DoctorEndpointHealth {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DoctorEndpointHealth {
            label,
            uri: raw.to_owned(),
            scheme: None,
            role,
            status: EndpointHealthStatus::InvalidUri,
            detail: "URI is empty".to_owned(),
            env_vars: Vec::new(),
        };
    }
    let parsed = match EndpointUri::parse(trimmed) {
        Ok(u) => u,
        Err(e) => {
            return DoctorEndpointHealth {
                label,
                uri: scrub_uri_userinfo_password(trimmed),
                scheme: None,
                role,
                status: EndpointHealthStatus::InvalidUri,
                detail: e.to_string(),
                env_vars: Vec::new(),
            };
        }
    };
    let scheme = parsed.scheme();
    let names = required_env_vars_for_uri(
        &parsed,
        &req.cloud,
        &req.nas,
        req.bearer_token_env.as_deref(),
    );
    let env_vars: Vec<EnvVarStatus> = names
        .into_iter()
        .map(|name| {
            let presence = lookup(&name);
            EnvVarStatus { name, presence }
        })
        .collect();

    let (status, detail) = assess_scheme_health(&parsed, scheme, req, &env_vars);
    DoctorEndpointHealth {
        label,
        uri: parsed.to_string(),
        scheme: Some(scheme),
        role,
        status,
        detail,
        env_vars,
    }
}

fn is_var_set(vars: &[EnvVarStatus], name: &str) -> bool {
    vars.iter()
        .find(|v| v.name == name)
        .is_some_and(|v| v.presence.is_present())
}

fn assess_bearer_or_oauth(
    token_env: &str,
    oauth: &OAuth2EnvConfig,
    def: OAuthDefaultsSpec,
    vars: &[EnvVarStatus],
) -> Option<&'static str> {
    if is_var_set(vars, token_env) {
        return Some("Bearer token env set");
    }
    let rt_name = oauth
        .refresh_token_env
        .as_deref()
        .unwrap_or(def.refresh_token_env);
    let id_name = oauth.client_id_env.as_deref().unwrap_or(def.client_id_env);
    let sc_name = oauth
        .client_secret_env
        .as_deref()
        .unwrap_or(def.client_secret_env);
    let has_token_url = oauth.token_url.is_some() || def.has_default_token_url;
    if is_var_set(vars, rt_name)
        && is_var_set(vars, id_name)
        && is_var_set(vars, sc_name)
        && has_token_url
    {
        return Some("OAuth2 refresh env set");
    }
    None
}

fn assess_scheme_health(
    uri: &EndpointUri,
    scheme: EndpointScheme,
    req: &DoctorRequest,
    env_vars: &[EnvVarStatus],
) -> (EndpointHealthStatus, String) {
    let any_remote = env_vars
        .iter()
        .any(|v| v.presence == EnvVarPresence::UnknownRemote);
    if any_remote {
        return (
            EndpointHealthStatus::Warning,
            "Env bindings are evaluated on a connected host daemon".to_owned(),
        );
    }

    match scheme {
        EndpointScheme::File => (EndpointHealthStatus::Ready, "Local file:// endpoint".into()),
        EndpointScheme::Http | EndpointScheme::Https => {
            if let Some(tok) = env_vars.first() {
                if tok.presence.is_present() {
                    (EndpointHealthStatus::Ready, "Bearer token env set".into())
                } else {
                    (
                        EndpointHealthStatus::MissingEnv,
                        format!("Missing {}", tok.name),
                    )
                }
            } else {
                (
                    EndpointHealthStatus::Ready,
                    "Unauthenticated HTTP(S)".into(),
                )
            }
        }
        EndpointScheme::S3 => {
            if req.cloud.s3.anonymous {
                (EndpointHealthStatus::Ready, "Anonymous S3 access".into())
            } else if is_var_set(env_vars, &req.cloud.s3.access_key_env)
                && is_var_set(env_vars, &req.cloud.s3.secret_key_env)
            {
                (EndpointHealthStatus::Ready, "S3 SigV4 env set".into())
            } else {
                (
                    EndpointHealthStatus::MissingEnv,
                    format!(
                        "Set {} & {}",
                        req.cloud.s3.access_key_env, req.cloud.s3.secret_key_env
                    ),
                )
            }
        }
        EndpointScheme::Gs => {
            if req.cloud.gcs.anonymous {
                (EndpointHealthStatus::Ready, "Anonymous GCS access".into())
            } else if let Some(msg) = assess_bearer_or_oauth(
                &req.cloud.gcs.token_env,
                &req.cloud.gcs.oauth,
                GCS_OAUTH_DEFAULTS,
                env_vars,
            ) {
                (EndpointHealthStatus::Ready, msg.into())
            } else {
                (
                    EndpointHealthStatus::MissingEnv,
                    format!(
                        "Set {} or complete OAuth2 refresh env",
                        req.cloud.gcs.token_env
                    ),
                )
            }
        }
        EndpointScheme::Az => {
            if req.cloud.azure.anonymous {
                (EndpointHealthStatus::Ready, "Anonymous Azure access".into())
            } else if let Some(msg) = assess_bearer_or_oauth(
                &req.cloud.azure.token_env,
                &req.cloud.azure.oauth,
                AZURE_OAUTH_DEFAULTS,
                env_vars,
            ) {
                (EndpointHealthStatus::Ready, msg.into())
            } else if is_var_set(env_vars, &req.cloud.azure.sas_env)
                || is_var_set(env_vars, &req.cloud.azure.account_key_env)
            {
                (
                    EndpointHealthStatus::Ready,
                    "Azure SAS/SharedKey env set".into(),
                )
            } else {
                (
                    EndpointHealthStatus::MissingEnv,
                    format!(
                        "Set {}, {}, {}, or OAuth2 refresh env",
                        req.cloud.azure.token_env,
                        req.cloud.azure.sas_env,
                        req.cloud.azure.account_key_env
                    ),
                )
            }
        }
        EndpointScheme::Gdrive
        | EndpointScheme::Dropbox
        | EndpointScheme::Box
        | EndpointScheme::OneDrive => {
            let (token_env, oauth) = match scheme {
                EndpointScheme::Gdrive => (&req.cloud.gdrive.token_env, &req.cloud.gdrive.oauth),
                EndpointScheme::Dropbox => (&req.cloud.dropbox.token_env, &req.cloud.dropbox.oauth),
                EndpointScheme::Box => (&req.cloud.box_drive.token_env, &req.cloud.box_drive.oauth),
                EndpointScheme::OneDrive => {
                    (&req.cloud.onedrive.token_env, &req.cloud.onedrive.oauth)
                }
                _ => unreachable!(),
            };
            let def = oauth_defaults_for(scheme).expect("cloud oauth defaults");
            if let Some(msg) = assess_bearer_or_oauth(token_env, oauth, def, env_vars) {
                (EndpointHealthStatus::Ready, msg.into())
            } else {
                (
                    EndpointHealthStatus::MissingEnv,
                    format!("Set {token_env} or complete OAuth2 refresh env"),
                )
            }
        }
        EndpointScheme::Sftp => {
            let has_pw = req
                .nas
                .sftp
                .password_env
                .as_deref()
                .is_some_and(|n| is_var_set(env_vars, n));
            let key_ready = req.nas.sftp.key_path.is_some()
                && req
                    .nas
                    .sftp
                    .key_passphrase_env
                    .as_deref()
                    .is_none_or(|n| is_var_set(env_vars, n));
            if has_pw || req.nas.sftp.use_agent || key_ready {
                (
                    EndpointHealthStatus::Ready,
                    if req.nas.sftp.use_agent {
                        "SSH agent / key / env".into()
                    } else {
                        "SFTP auth configured".into()
                    },
                )
            } else {
                (
                    EndpointHealthStatus::MissingEnv,
                    "Configure SSH agent, key_path, or password_env".into(),
                )
            }
        }
        EndpointScheme::Smb => {
            let uri_has_user = uri.smb_location().ok().and_then(|l| l.user).is_some();
            let has_user = uri_has_user || req.nas.smb.user.is_some();
            if let Some(pw_name) = &req.nas.smb.password_env {
                if is_var_set(env_vars, pw_name) {
                    (EndpointHealthStatus::Ready, "SMB password env set".into())
                } else {
                    (
                        EndpointHealthStatus::MissingEnv,
                        format!("Missing {pw_name}"),
                    )
                }
            } else if !has_user {
                (EndpointHealthStatus::Ready, "Guest/anonymous SMB".into())
            } else {
                (
                    EndpointHealthStatus::Warning,
                    "SMB user configured without password_env".into(),
                )
            }
        }
    }
}
