use std::collections::HashMap;

use mudroom_core::{
    AssetId, CloudLocation, EndpointScheme, EndpointUri, EntryMeta, GcsConfig, RelPath, Result,
    TransferError,
};
use serde::Deserialize;
use serde_json::json;

use super::auth::{CloudAuth, Env, OAuth2Defaults, TokenProvider, bad_cfg, enc, env_var};
use super::{
    Cancel, CloudEndpoint, CloudFetcher, CloudHttp, CloudOptions, CloudStore, MultipartSession,
    RangeSpec, SessionGuard, bad_io, meta_from_hdrs, parse_u64, quote_etag, redact, rfc3339_ns,
};
use crate::OpenedStream;
use crate::http::{check_ok, drain, hdr};

const DEFAULT_ENDPOINT: &str = "https://storage.googleapis.com";
const META_KEY: &str = "mudroom-blake3";
const META_HDR: &str = "x-goog-meta-mudroom-blake3";
pub const GCS_OAUTH_DEFAULTS: OAuth2Defaults = OAuth2Defaults {
    token_url: Some("https://oauth2.googleapis.com/token"),
    client_id_env: "MUDROOM_GCS_CLIENT_ID",
    client_secret_env: "MUDROOM_GCS_CLIENT_SECRET",
    refresh_token_env: "MUDROOM_GCS_REFRESH_TOKEN",
    scope: None,
};

/// Provider marker for [`GcsEndpoint`].
pub enum Gcs {}
/// Google Cloud Storage JSON API endpoint (Bearer or OAuth2 refresh, resumable uploads).
pub type GcsEndpoint = CloudEndpoint<Gcs>;

impl GcsEndpoint {
    pub fn new(uri: EndpointUri, cfg: &GcsConfig, opts: CloudOptions) -> Result<Self> {
        Self::from_lookup(uri, cfg, opts, &env_var)
    }
    pub fn from_lookup(
        uri: EndpointUri,
        c: &GcsConfig,
        o: CloudOptions,
        g: Env<'_>,
    ) -> Result<Self> {
        c.validate()?;
        let tok = if c.anonymous {
            None
        } else {
            let t = TokenProvider::from_lookup(
                &c.token_env,
                &c.oauth,
                GCS_OAUTH_DEFAULTS,
                o.timeout,
                g,
            )?;
            let msg = || {
                bad_cfg(format!(
                    "GCS auth missing: set '{}' or OAuth2 env",
                    c.token_env
                ))
            };
            Some(t.ok_or_else(msg)?)
        };
        Self::with_token(uri, c, o, tok)
    }
    pub fn with_token(
        uri: EndpointUri,
        c: &GcsConfig,
        opts: CloudOptions,
        tok: Option<TokenProvider>,
    ) -> Result<Self> {
        c.validate()?;
        if uri.scheme() != EndpointScheme::Gs {
            return Err(TransferError::InvalidUri(format!("not gs://: {uri}")));
        }
        let loc = uri.cloud_location()?;
        let base = c.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT);
        let http = CloudHttp::new(
            base,
            tok.map_or(CloudAuth::Anonymous, CloudAuth::Bearer),
            opts,
        )?;
        Ok(Self::wrap(uri, GcsStore { http, loc }))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcsList {
    items: Option<Vec<GcsObj>>,
    next_page_token: Option<String>,
}
#[derive(Deserialize)]
struct GcsObj {
    name: String,
    size: Option<String>,
    etag: Option<String>,
    generation: Option<String>,
    updated: Option<String>,
    metadata: Option<HashMap<String, String>>,
}
impl GcsObj {
    fn into_entry(self, key: String) -> Result<(EntryMeta, Option<String>)> {
        let mh = self.metadata.as_ref().and_then(|m| m.get(META_KEY));
        let meta = EntryMeta {
            key,
            size_bytes: parse_u64(self.size.as_deref(), "GCS size")?,
            mtime_ns: self.updated.as_deref().and_then(rfc3339_ns),
            etag: self.etag.as_deref().map(quote_etag),
            blake3: mh.and_then(|s| AssetId::from_hex(s.trim()).ok()),
        };
        Ok((meta, self.generation))
    }
}

struct GcsStore {
    http: CloudHttp,
    loc: CloudLocation,
}
impl GcsStore {
    fn stat_raw(&self, key: &RelPath) -> Result<Option<(EntryMeta, Option<String>)>> {
        let p = self.obj_path(key);
        let mut r = self.http.send(("GET", &p, &[], &[], &[]), None)?;
        if r.status().as_u16() == 404 {
            drain(&mut r);
            return Ok(None);
        }
        check_ok(r.status().as_u16(), &self.http.label(&p), "GCS stat")?;
        let text = self.http.read_text(&mut r, "GCS stat")?;
        let bad = |e| bad_io(format!("GCS stat JSON: {e}"), false);
        serde_json::from_str::<GcsObj>(&text)
            .map_err(bad)?
            .into_entry(key.to_string())
            .map(Some)
    }
}
impl CloudStore for GcsStore {
    fn http(&self) -> &CloudHttp {
        &self.http
    }
    fn loc(&self) -> &CloudLocation {
        &self.loc
    }
    fn meta_hdr(&self) -> &'static str {
        META_HDR
    }
    fn obj_path(&self, key: &RelPath) -> String {
        let (b, o) = (enc(&self.loc.bucket), enc(&self.loc.object_key(key)));
        self.http.path(&format!("storage/v1/b/{b}/o/{o}"))
    }
    fn list_page(&self, cur: Option<&str>) -> Result<(Vec<EntryMeta>, Option<String>)> {
        let p = self
            .http
            .path(&format!("storage/v1/b/{}/o", enc(&self.loc.bucket)));
        let pfx = self.loc.list_prefix();
        let mut q = Vec::new();
        if !pfx.is_empty() {
            q.push(("prefix", pfx.as_str()));
        }
        q.extend(cur.map(|c| ("pageToken", c)));
        let text = self
            .http
            .send_text(("GET", &p, &q, &[], &[]), "GCS list", None)?;
        let bad = |e| bad_io(format!("GCS list JSON: {e}"), false);
        let parsed: GcsList = serde_json::from_str(&text).map_err(bad)?;
        let mut out = Vec::new();
        for obj in parsed.items.unwrap_or_default() {
            let name = obj.name.clone();
            out.push(obj.into_entry(name)?.0);
        }
        Ok((out, parsed.next_page_token))
    }
    fn stat_obj(&self, key: &RelPath) -> Result<Option<EntryMeta>> {
        Ok(self.stat_raw(key)?.map(|(m, _)| m))
    }
    fn open_obj(&self, key: &RelPath) -> Result<OpenedStream> {
        let p = self.obj_path(key);
        let r = self
            .http
            .send(("GET", &p, &[("alt", "media")], &[], &[]), None)?;
        check_ok(r.status().as_u16(), &self.http.label(&p), "GCS GET")?;
        let meta = meta_from_hdrs(key, r.headers(), META_HDR);
        Ok(OpenedStream {
            reader: Box::new(r.into_body().into_reader()),
            meta,
        })
    }
    fn range_spec(&self, key: &RelPath) -> Result<RangeSpec> {
        let path = self.obj_path(key);
        let label = self.http.label(&path);
        let nf = || TransferError::NotFound(label.clone());
        let (meta, gen_id) = self.stat_raw(key)?.ok_or_else(nf)?;
        let mut query = vec![("alt".into(), "media".into())];
        query.extend(
            gen_id
                .iter()
                .map(|g| ("ifGenerationMatch".into(), g.clone())),
        );
        let fetcher = CloudFetcher {
            http: self.http.clone(),
            path,
            query,
            label,
            gen_id,
        };
        Ok(RangeSpec {
            len: meta.size_bytes,
            etag: meta.etag,
            range_ok: true,
            fetcher,
        })
    }
    fn put_single(&self, k: &RelPath, d: &[u8], h: AssetId, c: Cancel<'_>) -> Result<()> {
        let n = d.len() as u64;
        let mut g = SessionGuard(Some(self.start_mp(k, Some(h), Some(n), c)?));
        g.0.as_mut().unwrap().complete(d, n, h, c)?;
        g.0 = None;
        Ok(())
    }
    fn start_mp(
        &self,
        k: &RelPath,
        h: Option<AssetId>,
        total: Option<u64>,
        c: Cancel<'_>,
    ) -> Result<Box<dyn MultipartSession>> {
        let p = self
            .http
            .path(&format!("upload/storage/v1/b/{}/o", enc(&self.loc.bucket)));
        let name = self.loc.object_key(k);
        let body = match h {
            Some(h) => json!({ "name": name, "metadata": { META_KEY: h.to_hex() } }),
            None => json!({ "name": name }),
        }
        .to_string();
        let ts = total.map(|t| t.to_string());
        let mut hdrs = vec![
            ("Content-Type", "application/json; charset=UTF-8"),
            ("X-Upload-Content-Type", "application/octet-stream"),
        ];
        hdrs.extend(ts.as_deref().map(|t| ("X-Upload-Content-Length", t)));
        let q = [("uploadType", "resumable")];
        let mut r = self
            .http
            .send(("POST", &p, &q, &hdrs, body.as_bytes()), c)?;
        let loc = hdr(r.headers(), "location").map(|s| s.trim().to_owned());
        drain(&mut r);
        check_ok(r.status().as_u16(), &self.http.label(&p), "GCS init")?;
        let url = loc.ok_or_else(|| bad_io("GCS missing Location", true))?;
        self.http.check_origin(&url)?;
        Ok(Box::new(GcsUpload {
            http: self.http.clone(),
            url,
            off: 0,
        }))
    }
}

struct GcsUpload {
    http: CloudHttp,
    url: String,
    off: u64,
}
impl MultipartSession for GcsUpload {
    fn upload_part(&mut self, data: &[u8], c: Cancel<'_>) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = self.off + data.len() as u64 - 1;
        let cr = format!("bytes {}-{end}/*", self.off);
        let h = [
            ("Content-Type", "application/octet-stream"),
            ("Content-Range", &cr),
        ];
        let mut r = self.http.send_url(&self.url, ("PUT", &h, data), c)?;
        let ack = hdr(r.headers(), "range").map(str::to_owned);
        drain(&mut r);
        let st = r.status().as_u16();
        if st != 308 {
            return Err(TransferError::Http(
                st,
                format!("GCS chunk {}", redact(&self.url)),
            ));
        }
        let a = ack.ok_or_else(|| bad_io("GCS 308 missing Range ack", true))?;
        let got = a
            .trim()
            .strip_prefix("bytes=0-")
            .and_then(|s| s.parse().ok());
        if got != Some(end) {
            return Err(bad_io(format!("GCS partial ack '{a}', want {end}"), true));
        }
        self.off = end + 1;
        Ok(())
    }
    fn complete(&mut self, tail: &[u8], total: u64, _: AssetId, c: Cancel<'_>) -> Result<()> {
        let cr = if tail.is_empty() {
            format!("bytes */{total}")
        } else {
            format!(
                "bytes {}-{}/{total}",
                self.off,
                self.off + tail.len() as u64 - 1
            )
        };
        let h = [
            ("Content-Type", "application/octet-stream"),
            ("Content-Range", &cr),
        ];
        let mut r = self.http.send_url(&self.url, ("PUT", &h, tail), c)?;
        drain(&mut r);
        check_ok(r.status().as_u16(), redact(&self.url), "GCS finalize")
    }
    fn abort(&mut self) {
        if let Ok(mut r) = self.http.send_url(&self.url, ("DELETE", &[], &[]), None) {
            drain(&mut r);
        }
    }
}
