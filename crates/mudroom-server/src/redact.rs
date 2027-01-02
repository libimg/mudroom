use std::collections::BTreeSet;

use mudroom_core::{CloudConfig, MudroomConfig, NasConfig, OAuth2EnvConfig};
use mudroom_io::cloud::auth::OAuth2Defaults;
use mudroom_io::cloud::{
    azure::AZURE_OAUTH_DEFAULTS, box_drive::BOX_OAUTH_DEFAULTS, dropbox::DROPBOX_OAUTH_DEFAULTS,
    gcs::GCS_OAUTH_DEFAULTS, gdrive::GDRIVE_OAUTH_DEFAULTS, onedrive::ONEDRIVE_OAUTH_DEFAULTS,
};

#[derive(Clone)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    pub fn from_config(
        cfg: &MudroomConfig,
        bearer_token_env: Option<&str>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        Self::from_parts(&cfg.cloud, &cfg.nas, bearer_token_env, &[], env)
    }

    pub fn from_parts(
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

    pub fn merge(mut self, other: Self) -> Self {
        let mut set: BTreeSet<String> = self.secrets.into_iter().collect();
        set.extend(other.secrets);
        let mut sorted: Vec<String> = set.into_iter().collect();
        sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
        self.secrets = sorted;
        self
    }

    pub fn with_extra_secrets(mut self, extra_secrets: &[&str]) -> Self {
        let mut set: BTreeSet<String> = self.secrets.into_iter().collect();
        for &raw in extra_secrets {
            let trimmed = raw.trim();
            if raw.len() >= 5 {
                set.insert(raw.to_owned());
            }
            if trimmed.len() >= 5 {
                set.insert(trimmed.to_owned());
            }
        }
        let mut sorted: Vec<String> = set.into_iter().collect();
        sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
        self.secrets = sorted;
        self
    }

    pub fn scrub(&self, input: &str) -> String {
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
}
