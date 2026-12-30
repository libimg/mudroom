use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use mudroom_core::{
    AssetId, AzureConfig, CloudLocation, EndpointScheme, EndpointUri, EntryMeta, RelPath, Result,
    TransferError,
};

use super::auth::{
    AzureAuth, CloudAuth, Env, OAuth2Defaults, TokenProvider, bad_cfg, enc_path, env_opt, env_var,
};
use super::{
    Cancel, CloudEndpoint, CloudHttp, CloudOptions, CloudStore, MultipartSession, bad_io, child,
    expect_root, parse_u64, parse_xml, quote_etag, rfc2822_ns,
};
use crate::http::next_nonce;

// Azure Blob metadata names must be valid C# identifiers (underscore, not hyphen).
const META_BLAKE3: &str = "x-ms-meta-mudroom_blake3";
const MAX_BLOCKS: usize = 50_000;
pub const AZURE_OAUTH_DEFAULTS: OAuth2Defaults = OAuth2Defaults {
    token_url: None,
    client_id_env: "MUDROOM_AZURE_CLIENT_ID",
    client_secret_env: "MUDROOM_AZURE_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_AZURE_REFRESH_TOKEN",
    scope: Some("https://storage.azure.com/.default"),
};

/// Provider marker for [`AzureEndpoint`].
pub enum Azure {}
/// Azure Blob Storage REST endpoint (`az://<account>/<container>[/<prefix>]`).
pub type AzureEndpoint = CloudEndpoint<Azure>;

impl AzureEndpoint {
    pub fn new(uri: EndpointUri, cfg: &AzureConfig, opts: CloudOptions) -> Result<Self> {
        Self::from_lookup(uri, cfg, opts, &env_var)
    }
    pub fn from_lookup(
        uri: EndpointUri,
        c: &AzureConfig,
        o: CloudOptions,
        g: Env<'_>,
    ) -> Result<Self> {
        c.validate()?;
        if uri.scheme() != EndpointScheme::Az {
            return Err(TransferError::InvalidUri(format!("not az://: {uri}")));
        }
        let acct = uri.cloud_location()?.account.expect("validated az account");
        if !c.anonymous
            && let Some(pin) = env_opt(g, &c.account_env)
            && pin != acct
        {
            let m = format!("env '{}' pins '{pin}', refusing '{acct}'", c.account_env);
            return Err(bad_cfg(m));
        }
        let auth = if c.anonymous {
            AzureAuth::Anonymous
        } else if let Some(tp) =
            TokenProvider::from_lookup(&c.token_env, &c.oauth, AZURE_OAUTH_DEFAULTS, o.timeout, g)?
        {
            AzureAuth::Bearer(tp)
        } else if let Some(sas) = env_opt(g, &c.sas_env) {
            AzureAuth::sas(&sas)?
        } else if let Some(key) = env_opt(g, &c.account_key_env) {
            AzureAuth::shared_key(&acct, &key)?
        } else {
            let (t, s, k) = (&c.token_env, &c.sas_env, &c.account_key_env);
            return Err(bad_cfg(format!(
                "Azure auth missing: set '{t}', OAuth2, '{s}', or '{k}'"
            )));
        };
        Self::with_auth(uri, c, o, auth)
    }
    pub fn with_auth(
        uri: EndpointUri,
        c: &AzureConfig,
        opts: CloudOptions,
        auth: AzureAuth,
    ) -> Result<Self> {
        c.validate()?;
        if uri.scheme() != EndpointScheme::Az {
            return Err(TransferError::InvalidUri(format!("not az://: {uri}")));
        }
        let loc = uri.cloud_location()?;
        let acct = loc.account.as_deref().expect("validated az account");
        if let AzureAuth::SharedKey { account: ka, .. } = &auth
            && ka.as_ref() != acct
        {
            return Err(bad_cfg(format!("SharedKey account '{ka}' != '{acct}'")));
        }
        let (base, root) = match &c.endpoint {
            Some(ep) => (ep.clone(), format!("{acct}/{}", loc.bucket)),
            None => (
                format!("https://{acct}.blob.core.windows.net"),
                loc.bucket.clone(),
            ),
        };
        let http = CloudHttp::new(&base, CloudAuth::Azure(auth), opts)?;
        Ok(Self::wrap(uri, AzureStore { http, loc, root }))
    }
}

struct AzureStore {
    http: CloudHttp,
    loc: CloudLocation,
    root: String,
}
impl CloudStore for AzureStore {
    fn http(&self) -> &CloudHttp {
        &self.http
    }
    fn loc(&self) -> &CloudLocation {
        &self.loc
    }
    fn meta_hdr(&self) -> &'static str {
        META_BLAKE3
    }
    fn obj_path(&self, key: &RelPath) -> String {
        let k = enc_path(&self.loc.object_key(key));
        self.http.path(&format!("{}/{k}", self.root))
    }
    fn list_page(&self, cur: Option<&str>) -> Result<(Vec<EntryMeta>, Option<String>)> {
        let (p, pfx) = (self.http.path(&self.root), self.loc.list_prefix());
        let mut q = vec![("restype", "container"), ("comp", "list")];
        if !pfx.is_empty() {
            q.push(("prefix", &pfx));
        }
        q.extend(cur.map(|m| ("marker", m)));
        let text = self
            .http
            .send_text(("GET", &p, &q, &[], &[]), "Azure list", None)?;
        let doc = parse_xml(&text, "Azure list")?;
        let root = doc.root_element();
        expect_root(root, "EnumerationResults", "Azure list", false)?;
        let mut out = Vec::new();
        let blobs = root.children().find(|n| n.has_tag_name("Blobs"));
        for b in blobs
            .into_iter()
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("Blob"))
        {
            let key = child(b, "Name").ok_or_else(|| bad_io("Azure missing Name", false))?;
            let pr = b.children().find(|n| n.has_tag_name("Properties"));
            let pt = |tag| pr.and_then(|n| child(n, tag));
            out.push(EntryMeta {
                key: key.to_owned(),
                size_bytes: parse_u64(pt("Content-Length"), "Azure Content-Length")?,
                mtime_ns: pt("Last-Modified").and_then(rfc2822_ns),
                etag: pt("Etag").map(quote_etag),
                blake3: None,
            });
        }
        let next = child(root, "NextMarker").map(|s| s.trim().to_owned());
        Ok((out, next))
    }
    fn put_single(&self, k: &RelPath, d: &[u8], h: AssetId, c: Cancel<'_>) -> Result<()> {
        let (p, hs) = (self.obj_path(k), h.to_hex());
        let hdrs = [
            ("x-ms-blob-type", "BlockBlob"),
            ("Content-Type", "application/octet-stream"),
            (META_BLAKE3, &hs),
        ];
        self.http
            .send_ok(("PUT", &p, &[], &hdrs, d), "Azure Put Blob", c)
    }
    fn start_mp(
        &self,
        k: &RelPath,
        _: Option<AssetId>,
        _: Option<u64>,
        _: Cancel<'_>,
    ) -> Result<Box<dyn MultipartSession>> {
        let (_, _, nonce) = next_nonce();
        let (http, path) = (self.http.clone(), self.obj_path(k));
        Ok(Box::new(AzureUpload {
            http,
            path,
            nonce,
            blocks: Vec::new(),
        }))
    }
}

struct AzureUpload {
    http: CloudHttp,
    path: String,
    nonce: u64,
    blocks: Vec<String>,
}
impl MultipartSession for AzureUpload {
    fn upload_part(&mut self, data: &[u8], c: Cancel<'_>) -> Result<()> {
        let idx = self.blocks.len();
        if idx >= MAX_BLOCKS {
            return Err(bad_io("Azure upload exceeded 50000 blocks", false));
        }
        // Fixed 25-byte raw ID before base64 satisfies Azure's equal-length block ID rule.
        let id = B64.encode(format!("{:016x}-{idx:08}", self.nonce));
        let q = [("comp", "block"), ("blockid", id.as_str())];
        self.http
            .send_ok(("PUT", &self.path, &q, &[], data), "Azure Put Block", c)?;
        self.blocks.push(id);
        Ok(())
    }
    fn complete(&mut self, tail: &[u8], _: u64, h: AssetId, c: Cancel<'_>) -> Result<()> {
        if !tail.is_empty() {
            self.upload_part(tail, c)?;
        }
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>");
        self.blocks
            .iter()
            .for_each(|id| _ = write!(xml, "<Uncommitted>{id}</Uncommitted>"));
        xml.push_str("</BlockList>");
        let hs = h.to_hex();
        let hdrs = [
            ("Content-Type", "application/xml"),
            ("x-ms-blob-content-type", "application/octet-stream"),
            (META_BLAKE3, &hs),
        ];
        let q = [("comp", "blocklist")];
        let req = ("PUT", self.path.as_str(), &q[..], &hdrs[..], xml.as_bytes());
        self.http.send_ok(req, "Azure Put Block List", c)
    }
    fn abort(&mut self) {
        // Never issue Put Block List; Azure discards uncommitted blocks automatically.
        self.blocks.clear();
    }
}
