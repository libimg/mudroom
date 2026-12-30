use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use mudroom_core::{EndpointUri, OAuth2EnvConfig, Result, TransferError};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use ureq::{Agent, http::Request};
use url::form_urlencoded;

use crate::http::{build_agent, check_ok, read_bounded, ureq_err};
use crate::lock;

pub const AZURE_API_VERSION: &str = "2023-11-03";
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";
const DEFAULT_MARGIN: Duration = Duration::from_secs(60);
const MAX_TOKEN_BYTES: u64 = 64 * 1024;
const RFC3986: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
/// Environment variable lookup callback (enables deterministic, `unsafe`-free credential loading).
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;
/// Borrowed `(key, value)` pair for query parameters and HTTP headers.
pub type Kv<'a> = (&'a str, &'a str);
pub(crate) type Signed = (Vec<(String, String)>, Option<Arc<str>>);

pub(crate) fn bad_cfg(m: impl Into<String>) -> TransferError {
    TransferError::InvalidConfig(m.into())
}
pub(crate) fn enc(s: &str) -> String {
    utf8_percent_encode(s, RFC3986).to_string()
}
pub(crate) fn enc_path(s: &str) -> String {
    let parts: Vec<_> = s.split('/').map(enc).collect();
    parts.join("/")
}
pub(crate) fn enc_query(q: &[Kv<'_>]) -> String {
    let mut ps: Vec<_> = q.iter().map(|&(k, v)| (enc(k), enc(v))).collect();
    ps.sort();
    let out: Vec<_> = ps.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    out.join("&")
}
pub(super) fn hex_lower(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    b.iter().for_each(|x| _ = write!(s, "{x:02x}"));
    s
}
pub fn sha256_hex(b: &[u8]) -> String {
    hex_lower(&Sha256::digest(b))
}
fn hmac256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}
fn norm_ws(v: &str) -> String {
    v.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}
fn fmt_hdrs(map: &BTreeMap<String, String>) -> String {
    let mut s = String::new();
    map.iter().for_each(|(k, v)| _ = writeln!(s, "{k}:{v}"));
    s
}
fn safe_val<'a>(v: &'a str, label: &str) -> Result<&'a str> {
    let t = v.trim();
    if t.is_empty() || t.chars().any(char::is_control) {
        return Err(bad_cfg(format!("{label} empty or has control chars")));
    }
    Ok(t)
}
pub(crate) fn env_var(k: &str) -> Option<String> {
    std::env::var(k).ok()
}
pub(crate) fn env_opt(get: Env<'_>, k: &str) -> Option<String> {
    let v = get(k)?.trim().to_owned();
    (!v.is_empty()).then_some(v)
}
pub(crate) fn env_req(get: Env<'_>, k: &str) -> Result<String> {
    env_opt(get, k).ok_or_else(|| bad_cfg(format!("env '{k}' is not set or empty")))
}

/// Default env-var names and optional token endpoint for a provider's OAuth2 refresh flow.
#[derive(Debug, Clone, Copy)]
pub struct OAuth2Defaults {
    pub token_url: Option<&'static str>,
    pub client_id_env: &'static str,
    pub client_secret_env: &'static str,
    pub refresh_token_env: &'static str,
    pub scope: Option<&'static str>,
}

/// In-memory OAuth2 refresh-token credentials (never serialized; `Debug` redacted).
#[derive(Clone)]
pub struct OAuth2Credentials {
    pub token_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub scope: Option<String>,
    pub expiry_margin: Duration,
}
impl fmt::Debug for OAuth2Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OAuth2Credentials({}, [REDACTED])", self.token_url)
    }
}
impl OAuth2Credentials {
    pub fn from_lookup(c: &OAuth2EnvConfig, d: OAuth2Defaults, g: Env<'_>) -> Result<Option<Self>> {
        let rt = c.refresh_token_env.as_deref();
        let Some(refresh_token) = env_opt(g, rt.unwrap_or(d.refresh_token_env)) else {
            return Ok(None);
        };
        let id = c.client_id_env.as_deref().unwrap_or(d.client_id_env);
        let sc = c.client_secret_env.as_deref();
        let raw = c.token_url.as_deref().or(d.token_url);
        let raw = raw.ok_or_else(|| bad_cfg("OAuth2 token_url is required"))?;
        let url = EndpointUri::parse_http_base(raw).map_err(|e| bad_cfg(format!("OAuth2: {e}")))?;
        Ok(Some(Self {
            token_url: url.into(),
            client_id: env_req(g, id)?,
            client_secret: env_req(g, sc.unwrap_or(d.client_secret_env))?,
            refresh_token,
            scope: c.scope.clone().or_else(|| d.scope.map(str::to_owned)),
            expiry_margin: DEFAULT_MARGIN,
        }))
    }
}

#[derive(Deserialize)]
struct TokenResp {
    access_token: String,
    expires_in: Option<u64>,
    token_type: Option<String>,
    refresh_token: Option<String>,
}

struct OAuth2State {
    token: Option<(Arc<str>, Instant)>,
    refresh_token: String,
}

/// Thread-safe OAuth2 access-token cache with expiry margin, refresh-token rotation,
/// and single-flight refresh lock.
pub struct OAuth2Cache {
    agent: Agent,
    creds: OAuth2Credentials,
    state: Mutex<OAuth2State>,
}
impl fmt::Debug for OAuth2Cache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OAuth2Cache({:?})", self.creds)
    }
}
impl OAuth2Cache {
    pub fn new(creds: OAuth2Credentials, timeout: Duration) -> Result<Self> {
        let bad = |e| bad_cfg(format!("OAuth2 token_url: {e}"));
        EndpointUri::parse_http_base(&creds.token_url).map_err(bad)?;
        if creds.client_id.is_empty() || creds.refresh_token.is_empty() {
            return Err(bad_cfg("OAuth2 client_id and refresh_token required"));
        }
        let agent = build_agent(timeout, false, Some(0));
        let refresh_token = creds.refresh_token.clone();
        Ok(Self {
            agent,
            creds,
            state: Mutex::new(OAuth2State {
                token: None,
                refresh_token,
            }),
        })
    }
    pub fn access_token(&self) -> Result<Arc<str>> {
        let mut g = lock(&self.state);
        if let Some((t, exp)) = g.token.as_ref()
            && Instant::now() < *exp
        {
            return Ok(Arc::clone(t));
        }
        let (tok, exp, next_rt) = self.exchange(&g.refresh_token)?;
        if let Some(rt) = next_rt {
            g.refresh_token = rt;
        }
        g.token = Some((Arc::clone(&tok), exp));
        Ok(tok)
    }
    pub fn invalidate(&self, stale: &str) {
        let mut g = lock(&self.state);
        if g.token.as_ref().is_some_and(|(t, _)| t.as_ref() == stale) {
            g.token = None;
        }
    }
    fn exchange(&self, refresh_token: &str) -> Result<(Arc<str>, Instant, Option<String>)> {
        let c = &self.creds;
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("grant_type", "refresh_token")
            .append_pair("client_id", &c.client_id)
            .append_pair("client_secret", &c.client_secret)
            .append_pair("refresh_token", refresh_token);
        if let Some(sc) = &c.scope {
            form.append_pair("scope", sc);
        }
        let body = form.finish();
        let req = Request::builder()
            .method("POST")
            .uri(&c.token_url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Content-Length", body.len().to_string())
            .header("Accept-Encoding", "identity")
            .body(body.as_bytes())
            .map_err(|e| TransferError::InvalidUri(format!("OAuth2 POST: {e}")))?;
        let mut r = self
            .agent
            .run(req)
            .map_err(|e| ureq_err("POST", &c.token_url, e))?;
        check_ok(r.status().as_u16(), &c.token_url, "OAuth2 token")?;
        let ioe = |m: String| TransferError::Io(m, false);
        let raw = read_bounded(&mut r.body_mut().as_reader(), MAX_TOKEN_BYTES, "oauth2");
        let raw = raw.map_err(|e| ioe(e.to_string()))?;
        let tr: TokenResp =
            serde_json::from_slice(&raw).map_err(|e| ioe(format!("OAuth2: {e}")))?;
        if tr
            .token_type
            .as_deref()
            .is_some_and(|t| !t.eq_ignore_ascii_case("bearer"))
        {
            return Err(bad_cfg(format!(
                "unsupported OAuth2 token_type {:?}",
                tr.token_type
            )));
        }
        let tok = safe_val(&tr.access_token, "OAuth2 access_token")?;
        let next_rt = tr
            .refresh_token
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| safe_val(s, "OAuth2 refresh_token").map(str::to_owned))
            .transpose()?;
        let ttl = Duration::from_secs(tr.expires_in.unwrap_or(3600).min(86_400 * 365));
        let usable = ttl.checked_sub(c.expiry_margin).unwrap_or(ttl / 2);
        Ok((Arc::from(tok), Instant::now() + usable, next_rt))
    }
}

/// Reusable Bearer token provider (static env token or cached OAuth2 refresh flow).
#[derive(Clone)]
pub enum TokenProvider {
    Static(Arc<str>),
    OAuth2(Arc<OAuth2Cache>),
}
impl fmt::Debug for TokenProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Static(_) => f.write_str("TokenProvider::Static([REDACTED])"),
            Self::OAuth2(c) => write!(f, "TokenProvider::OAuth2({c:?})"),
        }
    }
}
impl TokenProvider {
    pub fn bearer(token: &str) -> Result<Self> {
        Ok(Self::Static(Arc::from(safe_val(token, "bearer token")?)))
    }
    pub fn oauth2(creds: OAuth2Credentials, timeout: Duration) -> Result<Self> {
        Ok(Self::OAuth2(Arc::new(OAuth2Cache::new(creds, timeout)?)))
    }
    pub fn from_lookup(
        tok_env: &str,
        oauth: &OAuth2EnvConfig,
        def: OAuth2Defaults,
        timeout: Duration,
        get: Env<'_>,
    ) -> Result<Option<Self>> {
        if let Some(t) = env_opt(get, tok_env) {
            return Self::bearer(&t).map(Some);
        }
        OAuth2Credentials::from_lookup(oauth, def, get)?
            .map(|c| Self::oauth2(c, timeout))
            .transpose()
    }
    pub fn token(&self) -> Result<Arc<str>> {
        match self {
            Self::Static(t) => Ok(Arc::clone(t)),
            Self::OAuth2(c) => c.access_token(),
        }
    }
    pub fn invalidate(&self, stale: &str) -> bool {
        let Self::OAuth2(c) = self else { return false };
        c.invalidate(stale);
        true
    }
}

/// Canonical request inputs for [`SigV4Signer::sign`].
pub struct SignInput<'a> {
    pub method: &'a str,
    pub canonical_uri: &'a str,
    pub query: &'a [Kv<'a>],
    pub host: &'a str,
    pub headers: &'a [Kv<'a>],
    pub payload_hash: &'a str,
    pub now: DateTime<Utc>,
}

/// Compact pure-Rust AWS Signature Version 4 signer (`HMAC-SHA256`, `Debug` redacted).
#[derive(Clone)]
pub struct SigV4Signer {
    ak: Arc<str>,
    sk: Arc<str>,
    st: Option<Arc<str>>,
    region: Arc<str>,
    service: Arc<str>,
}
impl fmt::Debug for SigV4Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SigV4Signer({}/{}, [REDACTED])",
            self.region, self.service
        )
    }
}
impl SigV4Signer {
    pub fn new(ak: &str, sk: &str, st: Option<&str>, region: &str, service: &str) -> Result<Self> {
        let st = st.map(str::trim).filter(|s| !s.is_empty());
        let st = st.map(|s| safe_val(s, "AWS session token")).transpose()?;
        Ok(Self {
            ak: Arc::from(safe_val(ak, "AWS access key")?),
            sk: Arc::from(safe_val(sk, "AWS secret key")?),
            st: st.map(Arc::from),
            region: Arc::from(safe_val(region, "AWS region")?),
            service: Arc::from(safe_val(service, "AWS service")?),
        })
    }
    /// Return signed `x-amz-date`, `x-amz-content-sha256`, optional `x-amz-security-token`,
    /// and `authorization` headers.
    pub fn sign(&self, i: &SignInput<'_>) -> Vec<(String, String)> {
        let ts = i.now.format("%Y%m%dT%H%M%SZ").to_string();
        let day = &ts[..8];
        let mut out: Vec<(String, String)> = vec![
            ("x-amz-date".into(), ts.clone()),
            ("x-amz-content-sha256".into(), i.payload_hash.into()),
        ];
        if let Some(st) = &self.st {
            out.push(("x-amz-security-token".into(), st.to_string()));
        }
        let mut map = BTreeMap::from([("host".to_owned(), norm_ws(i.host))]);
        i.headers
            .iter()
            .for_each(|(k, v)| _ = map.insert(k.to_ascii_lowercase(), norm_ws(v)));
        out.iter()
            .for_each(|(k, v)| _ = map.insert(k.clone(), norm_ws(v)));
        let (ch, cq) = (fmt_hdrs(&map), enc_query(i.query));
        let sh = map.keys().cloned().collect::<Vec<_>>().join(";");
        let (m, u, ph) = (i.method, i.canonical_uri, i.payload_hash);
        let creq = format!("{m}\n{u}\n{cq}\n{ch}\n{sh}\n{ph}");
        let scope = format!("{day}/{}/{}/aws4_request", self.region, self.service);
        let sts = format!(
            "AWS4-HMAC-SHA256\n{ts}\n{scope}\n{}",
            sha256_hex(creq.as_bytes())
        );
        let k = hmac256(format!("AWS4{}", self.sk).as_bytes(), day.as_bytes());
        let k = hmac256(
            &hmac256(&k, self.region.as_bytes()),
            self.service.as_bytes(),
        );
        let sig = hex_lower(&hmac256(&hmac256(&k, b"aws4_request"), sts.as_bytes()));
        let ak = &self.ak;
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={ak}/{scope}, SignedHeaders={sh}, Signature={sig}"
        );
        out.push(("authorization".into(), auth));
        out
    }
}

/// Azure Blob Storage authentication (`Debug` redacted).
#[derive(Clone)]
pub enum AzureAuth {
    Anonymous,
    Bearer(TokenProvider),
    /// Raw pre-encoded SAS query string (without leading `?`), preserved verbatim.
    Sas(Arc<str>),
    SharedKey {
        account: Arc<str>,
        key: Arc<[u8]>,
    },
}
impl fmt::Debug for AzureAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anonymous => f.write_str("AzureAuth::Anonymous"),
            Self::Bearer(t) => write!(f, "AzureAuth::Bearer({t:?})"),
            Self::Sas(_) => f.write_str("AzureAuth::Sas([REDACTED])"),
            Self::SharedKey { account, .. } => {
                write!(f, "AzureAuth::SharedKey({account}, [REDACTED])")
            }
        }
    }
}
impl AzureAuth {
    pub fn sas(raw: &str) -> Result<Self> {
        let s = raw.trim();
        let s = s.strip_prefix('?').unwrap_or(s);
        let bad = |c: char| c.is_control() || c.is_whitespace() || c == '#';
        if s.is_empty() || !s.contains('=') || s.chars().any(bad) {
            return Err(bad_cfg("invalid Azure SAS query string"));
        }
        Ok(Self::Sas(Arc::from(s)))
    }
    pub fn shared_key(account: &str, key_b64: &str) -> Result<Self> {
        let bad = |_| bad_cfg("invalid base64 Azure storage account key");
        let key = B64.decode(key_b64.trim()).map_err(bad)?;
        if key.is_empty() {
            return Err(bad_cfg("Azure storage account key is empty"));
        }
        Ok(Self::SharedKey {
            account: Arc::from(account),
            key: Arc::from(key),
        })
    }
    pub(crate) fn sign(&self, i: &SignInput<'_>, len: usize) -> Result<Signed> {
        let date = i.now.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let mut out: Vec<(String, String)> = vec![
            ("x-ms-date".into(), date),
            ("x-ms-version".into(), AZURE_API_VERSION.into()),
        ];
        match self {
            Self::Anonymous | Self::Sas(_) => Ok((out, None)),
            Self::Bearer(tp) => {
                let t = tp.token()?;
                out.push(("authorization".into(), format!("Bearer {t}")));
                Ok((out, Some(t)))
            }
            Self::SharedKey { account, key } => {
                let h = |n: &str| {
                    let it = i.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n));
                    it.map_or("", |(_, v)| *v)
                };
                let cl = match len {
                    0 => String::new(),
                    n => n.to_string(),
                };
                let mut ms = BTreeMap::new();
                for &(k, v) in i.headers {
                    let lk = k.to_ascii_lowercase();
                    if lk.starts_with("x-ms-") {
                        ms.insert(lk, norm_ws(v));
                    }
                }
                out.iter()
                    .for_each(|(k, v)| _ = ms.insert(k.clone(), norm_ws(v)));
                let mut qp: BTreeMap<String, Vec<&str>> = BTreeMap::new();
                i.query
                    .iter()
                    .for_each(|&(k, v)| qp.entry(k.to_ascii_lowercase()).or_default().push(v));
                let mut cr = format!("/{account}{}", i.canonical_uri);
                for (k, mut vs) in qp {
                    vs.sort_unstable();
                    let _ = write!(cr, "\n{k}:{}", vs.join(","));
                }
                let cols = [
                    i.method,
                    h("content-encoding"),
                    h("content-language"),
                    &cl,
                    h("content-md5"),
                    h("content-type"),
                    "",
                    h("if-modified-since"),
                    h("if-match"),
                    h("if-none-match"),
                    h("if-unmodified-since"),
                    h("range"),
                ];
                let sts = format!("{}\n{}{cr}", cols.join("\n"), fmt_hdrs(&ms));
                let sig = B64.encode(hmac256(key, sts.as_bytes()));
                out.push(("authorization".into(), format!("SharedKey {account}:{sig}")));
                Ok((out, None))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum CloudAuth {
    Anonymous,
    Bearer(TokenProvider),
    SigV4(SigV4Signer),
    Azure(AzureAuth),
}
impl CloudAuth {
    pub(crate) fn sas(&self) -> Option<&str> {
        match self {
            Self::Azure(AzureAuth::Sas(s)) => Some(s),
            _ => None,
        }
    }
    pub(crate) fn invalidate(&self, stale: &str) -> bool {
        match self {
            Self::Bearer(tp) | Self::Azure(AzureAuth::Bearer(tp)) => tp.invalidate(stale),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn hdr_val<'a>(h: &'a [(String, String)], k: &str) -> &'a str {
        h.iter().find(|(n, _)| n == k).unwrap().1.as_str()
    }

    #[test]
    fn sigv4_matches_official_aws_s3_vectors_and_redacts_debug() {
        let signer = SigV4Signer::new(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            None,
            "us-east-1",
            "s3",
        )
        .unwrap();
        let now = Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap();
        let empty = sha256_hex(b"");

        // AWS S3 SigV4 docs Example: GET Object with Range.
        let h = signer.sign(&SignInput {
            method: "GET",
            canonical_uri: "/test.txt",
            query: &[],
            host: "examplebucket.s3.amazonaws.com",
            headers: &[("Range", "bytes=0-9")],
            payload_hash: &empty,
            now,
        });
        assert_eq!(
            hdr_val(&h, "authorization"),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );

        // AWS S3 SigV4 docs Example: GET Bucket (List Objects), unsorted query input.
        let h2 = signer.sign(&SignInput {
            method: "GET",
            canonical_uri: "/",
            query: &[("prefix", "J"), ("max-keys", "2")],
            host: "examplebucket.s3.amazonaws.com",
            headers: &[],
            payload_hash: &empty,
            now,
        });
        assert_eq!(
            hdr_val(&h2, "authorization"),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
             Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );

        // UNSIGNED-PAYLOAD + session token + Debug redaction.
        let sts = SigV4Signer::new("AKID", "SECRETVAL", Some("SESSTOK"), "auto", "s3").unwrap();
        let h3 = sts.sign(&SignInput {
            method: "PUT",
            canonical_uri: "/b/a%20b.jpg",
            query: &[],
            host: "127.0.0.1:9000",
            headers: &[("Content-Type", "application/octet-stream")],
            payload_hash: UNSIGNED_PAYLOAD,
            now,
        });
        assert_eq!(hdr_val(&h3, "x-amz-content-sha256"), UNSIGNED_PAYLOAD);
        assert_eq!(hdr_val(&h3, "x-amz-security-token"), "SESSTOK");
        assert!(hdr_val(&h3, "authorization").contains("x-amz-security-token"));
        let dbg = format!("{sts:?}");
        assert!(!dbg.contains("SECRETVAL") && !dbg.contains("SESSTOK") && !dbg.contains("AKID"));
        assert!(SigV4Signer::new("AK\nID", "SK", None, "us-east-1", "s3").is_err());
    }

    #[test]
    fn azure_shared_key_and_sas_signing_and_redaction() {
        let raw_key = b"0123456789abcdef0123456789abcdef";
        let auth = AzureAuth::shared_key("myacct", &B64.encode(raw_key)).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 30, 1, 2, 3).unwrap();
        let (h, tok) = auth
            .sign(
                &SignInput {
                    method: "PUT",
                    canonical_uri: "/myacct/photos/a.jpg",
                    query: &[
                        ("restype", "container"),
                        ("Comp", "list"),
                        ("tag", "b"),
                        ("tag", "a"),
                    ],
                    host: "127.0.0.1:10000",
                    headers: &[
                        ("x-ms-blob-type", "BlockBlob"),
                        ("Content-Type", "text/plain"),
                    ],
                    payload_hash: "",
                    now,
                },
                0,
            )
            .unwrap();
        assert!(tok.is_none());
        let expected_sts = format!(
            "PUT\n\n\n\n\ntext/plain\n\n\n\n\n\n\n\
             x-ms-blob-type:BlockBlob\n\
             x-ms-date:Wed, 30 Dec 2026 01:02:03 GMT\n\
             x-ms-version:{AZURE_API_VERSION}\n\
             /myacct/myacct/photos/a.jpg\ncomp:list\nrestype:container\ntag:a,b"
        );
        let expected_sig = B64.encode(hmac256(raw_key, expected_sts.as_bytes()));
        assert_eq!(
            hdr_val(&h, "authorization"),
            format!("SharedKey myacct:{expected_sig}")
        );

        let sas = AzureAuth::sas("?sv=2023-11-03&sig=a%2Bb%2Fc%3D").unwrap();
        assert_eq!(
            CloudAuth::Azure(sas.clone()).sas(),
            Some("sv=2023-11-03&sig=a%2Bb%2Fc%3D")
        );
        assert!(!format!("{sas:?}").contains("a%2Bb"));
        assert!(!format!("{auth:?}").contains(&B64.encode(raw_key)));
        assert!(AzureAuth::sas("?noequals").is_err());
        assert!(AzureAuth::sas("sv=1&sig=a#frag").is_err());
        assert!(AzureAuth::shared_key("myacct", "!!!not-b64!!!").is_err());
        let tp = TokenProvider::bearer("TOPSECRET").unwrap();
        assert!(!format!("{tp:?}").contains("TOPSECRET"));
    }
}
