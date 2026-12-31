use std::fmt::Write as _;

use mudroom_core::{
    AssetId, CloudLocation, EndpointScheme, EndpointUri, EntryMeta, RelPath, Result, S3Config,
    TransferError,
};
use url::Url;

use super::auth::{CloudAuth, Env, SigV4Signer, bad_cfg, enc_path, env_opt, env_req, env_var};
use super::{
    Cancel, CloudEndpoint, CloudHttp, CloudOptions, CloudStore, MultipartSession, bad_io, child,
    expect_root, parse_u64, parse_xml, quote_etag, rfc3339_ns, xml_esc,
};
use crate::http::{check_ok, drain, hdr};

const META_BLAKE3: &str = "x-amz-meta-mudroom-blake3";
const MAX_PARTS: u32 = 10_000;

/// Provider marker for [`S3Endpoint`].
pub enum S3 {}
/// AWS S3 and S3-compatible (R2, MinIO, Ceph) endpoint using pure-Rust SigV4 over `ureq`.
pub type S3Endpoint = CloudEndpoint<S3>;

impl S3Endpoint {
    pub fn new(uri: EndpointUri, cfg: &S3Config, opts: CloudOptions) -> Result<Self> {
        Self::from_lookup(uri, cfg, opts, &env_var)
    }
    pub fn from_lookup(
        uri: EndpointUri,
        c: &S3Config,
        o: CloudOptions,
        g: Env<'_>,
    ) -> Result<Self> {
        c.validate()?;
        let signer = if c.anonymous {
            None
        } else {
            let (ak, sk) = (
                env_req(g, &c.access_key_env)?,
                env_req(g, &c.secret_key_env)?,
            );
            let st = env_opt(g, &c.session_token_env);
            Some(SigV4Signer::new(&ak, &sk, st.as_deref(), &c.region, "s3")?)
        };
        Self::with_signer(uri, c, o, signer)
    }
    pub fn with_signer(
        uri: EndpointUri,
        c: &S3Config,
        opts: CloudOptions,
        signer: Option<SigV4Signer>,
    ) -> Result<Self> {
        c.validate()?;
        if uri.scheme() != EndpointScheme::S3 {
            return Err(TransferError::InvalidUri(format!("not s3://: {uri}")));
        }
        let loc = uri.cloud_location()?;
        let def = || format!("https://s3.{}.amazonaws.com", c.region);
        let raw = c.endpoint.clone().unwrap_or_else(def);
        let ps = c
            .path_style
            .unwrap_or(c.endpoint.is_some() || loc.bucket.contains('.'));
        let base = if ps {
            raw
        } else {
            let ep = EndpointUri::parse_http_base(&raw)?;
            let mut u = Url::parse(ep.as_str()).expect("validated URL");
            let host = format!("{}.{}", loc.bucket, u.host_str().expect("host"));
            u.set_host(Some(&host))
                .map_err(|e| bad_cfg(format!("S3 vhost: {e}")))?;
            u.into()
        };
        let http = CloudHttp::new(
            &base,
            signer.map_or(CloudAuth::Anonymous, CloudAuth::SigV4),
            opts,
        )?;
        Ok(Self::wrap(
            uri,
            S3Store {
                http,
                loc,
                path_style: ps,
            },
        ))
    }
}

struct S3Store {
    http: CloudHttp,
    loc: CloudLocation,
    path_style: bool,
}
impl CloudStore for S3Store {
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
        let rel = if self.path_style {
            format!("{}/{k}", self.loc.bucket)
        } else {
            k
        };
        self.http.path(&rel)
    }
    fn list_page(&self, cur: Option<&str>) -> Result<(Vec<EntryMeta>, Option<String>)> {
        let bp = self.http.path(if self.path_style {
            &self.loc.bucket
        } else {
            ""
        });
        let pfx = self.loc.list_prefix();
        let mut q = vec![("list-type", "2")];
        if !pfx.is_empty() {
            q.push(("prefix", &pfx));
        }
        q.extend(cur.map(|c| ("continuation-token", c)));
        let text = self
            .http
            .send_text(("GET", &bp, &q, &[], &[]), "S3 list", None)?;
        let doc = parse_xml(&text, "S3 list")?;
        let root = doc.root_element();
        expect_root(root, "ListBucketResult", "S3 list", false)?;
        let mut out = Vec::new();
        for n in root.children().filter(|n| n.has_tag_name("Contents")) {
            let key = child(n, "Key").ok_or_else(|| bad_io("S3 missing Key", false))?;
            out.push(EntryMeta {
                key: key.to_owned(),
                size_bytes: parse_u64(child(n, "Size"), "S3 Size")?,
                mtime_ns: child(n, "LastModified").and_then(rfc3339_ns),
                etag: child(n, "ETag").map(quote_etag),
                blake3: None,
            });
        }
        let trunc =
            child(root, "IsTruncated").is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));
        let next = if trunc {
            let t = child(root, "NextContinuationToken")
                .map(str::trim)
                .filter(|s| !s.is_empty());
            Some(
                t.ok_or_else(|| bad_io("S3 missing NextContinuationToken", false))?
                    .into(),
            )
        } else {
            None
        };
        Ok((out, next))
    }
    fn put_single(&self, k: &RelPath, d: &[u8], h: AssetId, c: Cancel<'_>) -> Result<()> {
        let (p, hs) = (self.obj_path(k), h.to_hex());
        let hdrs = [
            ("content-type", "application/octet-stream"),
            (META_BLAKE3, &hs),
        ];
        self.http.send_ok(("PUT", &p, &[], &hdrs, d), "S3 PUT", c)
    }
    fn start_mp(
        &self,
        k: &RelPath,
        h: Option<AssetId>,
        _: Option<u64>,
        c: Cancel<'_>,
    ) -> Result<Box<dyn MultipartSession>> {
        let (path, hs) = (self.obj_path(k), h.map(AssetId::to_hex));
        let mut hdrs = vec![("content-type", "application/octet-stream")];
        hdrs.extend(hs.as_deref().map(|v| (META_BLAKE3, v)));
        let req = (
            "POST",
            path.as_str(),
            &[("uploads", "")][..],
            &hdrs[..],
            &[][..],
        );
        let text = self.http.send_text(req, "S3 CreateMultipartUpload", c)?;
        let doc = parse_xml(&text, "S3 CreateMultipartUpload")?;
        let id = child(doc.root_element(), "UploadId")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let id = id
            .ok_or_else(|| bad_io("S3 missing UploadId", false))?
            .into();
        Ok(Box::new(S3Upload {
            http: self.http.clone(),
            path,
            id,
            parts: Vec::new(),
        }))
    }
}

struct S3Upload {
    http: CloudHttp,
    path: String,
    id: String,
    parts: Vec<(u32, String)>,
}
impl MultipartSession for S3Upload {
    fn upload_part(&mut self, data: &[u8], c: Cancel<'_>) -> Result<()> {
        let num = self.parts.len() as u32 + 1;
        if num > MAX_PARTS {
            return Err(bad_io("S3 multipart exceeded 10000 parts", false));
        }
        let ns = num.to_string();
        let q = [("partNumber", ns.as_str()), ("uploadId", &self.id)];
        let mut r = self.http.send(("PUT", &self.path, &q, &[], data), c)?;
        let et = hdr(r.headers(), "etag").map(|s| s.trim().to_owned());
        drain(&mut r);
        check_ok(
            r.status().as_u16(),
            &self.http.label(&self.path),
            "S3 UploadPart",
        )?;
        let et = et
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad_io("S3 missing ETag", true))?;
        self.parts.push((num, et));
        Ok(())
    }
    fn complete(&mut self, tail: &[u8], _: u64, _: AssetId, c: Cancel<'_>) -> Result<()> {
        if !tail.is_empty() || self.parts.is_empty() {
            self.upload_part(tail, c)?;
        }
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (n, et) in &self.parts {
            let e = xml_esc(et);
            let _ = write!(
                xml,
                "<Part><PartNumber>{n}</PartNumber><ETag>{e}</ETag></Part>"
            );
        }
        xml.push_str("</CompleteMultipartUpload>");
        let (q, h) = (
            [("uploadId", self.id.as_str())],
            [("content-type", "application/xml")],
        );
        let req = ("POST", self.path.as_str(), &q[..], &h[..], xml.as_bytes());
        let text = self.http.send_text(req, "S3 CompleteMultipartUpload", c)?;
        let doc = parse_xml(&text, "S3 CompleteMultipartUpload")
            .map_err(|e| bad_io(e.to_string(), true))?;
        let root = doc.root_element();
        expect_root(root, "CompleteMultipartUploadResult", "S3 complete", true)
    }
    fn abort(&mut self) {
        let q = [("uploadId", self.id.as_str())];
        let _ = self
            .http
            .send_ok(("DELETE", &self.path, &q, &[], &[]), "S3 abort", None);
    }
}
