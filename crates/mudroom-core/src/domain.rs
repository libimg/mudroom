use std::{fmt, str::FromStr};

use chrono::{DateTime, NaiveDate};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

pub type Result<T> = std::result::Result<T, TransferError>;

macro_rules! str_newtype {
    ($ty:ty, $parse:path, $as_str:ident) => {
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.$as_str())
            }
        }
        impl FromStr for $ty {
            type Err = TransferError;
            fn from_str(s: &str) -> Result<Self> {
                $parse(s)
            }
        }
        impl TryFrom<String> for $ty {
            type Error = TransferError;
            fn try_from(s: String) -> Result<Self> {
                $parse(&s)
            }
        }
        impl From<$ty> for String {
            fn from(v: $ty) -> Self {
                v.$as_str().into()
            }
        }
    };
}

macro_rules! serde_from_str {
    ($($ty:ty => $label:literal),+ $(,)?) => {$(
        impl std::str::FromStr for $ty {
            type Err = $crate::TransferError;
            fn from_str(s: &str) -> $crate::Result<Self> {
                let n = s.to_ascii_lowercase().replace('-', "_");
                let d = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&n);
                let bad = |_| $crate::TransferError::InvalidConfig(format!("bad {} '{s}'", $label));
                <Self as serde::Deserialize>::deserialize(d).map_err(bad)
            }
        }
    )+};
}
pub(crate) use serde_from_str;

/// 32-byte `blake3` content digest serialized as 64-char lowercase hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AssetId(pub blake3::Hash);
impl AssetId {
    pub const fn from_bytes(b: [u8; 32]) -> Self {
        Self(blake3::Hash::from_bytes(b))
    }
    pub fn from_hex(s: &str) -> Result<Self> {
        let bad = |e| TransferError::InvalidConfig(format!("blake3: {e}"));
        blake3::Hash::from_hex(s).map(Self).map_err(bad)
    }
    pub fn to_hex(self) -> String {
        self.0.to_hex().to_string()
    }
    pub fn short_hex_8(self) -> String {
        self.0.to_hex()[..8].to_owned()
    }
}
str_newtype!(AssetId, AssetId::from_hex, to_hex);

pub const DEFAULT_SFTP_PORT: u16 = 22;
pub const DEFAULT_SMB_PORT: u16 = 445;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointScheme {
    File,
    Http,
    Https,
    Smb,
    S3,
    Gs,
    Az,
    Gdrive,
    Dropbox,
    Box,
    OneDrive,
    Sftp,
}
impl EndpointScheme {
    pub const fn is_http(self) -> bool {
        matches!(self, Self::Http | Self::Https)
    }
    pub const fn is_nas(self) -> bool {
        matches!(self, Self::Sftp | Self::Smb)
    }
    pub const fn is_cloud(self) -> bool {
        matches!(
            self,
            Self::S3
                | Self::Gs
                | Self::Az
                | Self::Gdrive
                | Self::Dropbox
                | Self::Box
                | Self::OneDrive
        )
    }
    pub const fn is_remote(self) -> bool {
        !matches!(self, Self::File)
    }
}

/// Parsed `sftp://[user@]host[:port]/path` endpoint components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpLocation {
    pub user: Option<String>,
    pub host: String,
    pub port: u16,
    /// Normalized absolute POSIX path (`"/"` or `"/a/b"`).
    pub path: String,
}

/// Parsed `smb://[[domain;][user]@]host[:port]/share[/path]` endpoint components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmbLocation {
    pub domain: Option<String>,
    pub user: Option<String>,
    pub host: String,
    pub port: u16,
    pub share: String,
    /// Normalized forward-slash path inside the share (`""` for share root).
    pub path: String,
}

/// Target drive parsed from an `onedrive://` URI.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OneDriveTarget {
    Me,
    Drive(String),
}

/// Parsed cloud coordinates from `s3://`, `gs://`, `az://`, `gdrive://`, `dropbox://`, `box://`,
/// or `onedrive://`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CloudLocation {
    pub scheme: EndpointScheme,
    /// Storage account (`az://`) or `"drives"` discriminator (`onedrive://drives/<id>` / `<id>`).
    pub account: Option<String>,
    /// Bucket (`s3://`, `gs://`), container (`az://`), drive (`gdrive://`, `onedrive://`),
    /// `"root"` (`dropbox://`), or folder ID (`box://`).
    pub bucket: String,
    /// Decoded key prefix without leading or trailing slashes (`""` at root).
    pub prefix: String,
}
impl CloudLocation {
    pub fn object_key(&self, key: &RelPath) -> String {
        if self.prefix.is_empty() {
            key.to_string()
        } else {
            format!("{}/{key}", self.prefix)
        }
    }
    pub fn list_prefix(&self) -> String {
        if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.prefix)
        }
    }
    pub fn strip_prefix<'a>(&self, full: &'a str) -> Option<&'a str> {
        if self.prefix.is_empty() {
            Some(full)
        } else {
            full.strip_prefix(&self.prefix)?.strip_prefix('/')
        }
    }
}

fn valid_cloud_name(s: &str, max: usize, extra: &[u8], forbid: Option<&str>) -> bool {
    let b = s.as_bytes();
    let alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    (3..=max).contains(&b.len())
        && alnum(b[0])
        && alnum(b[b.len() - 1])
        && b.iter().all(|&c| alnum(c) || extra.contains(&c))
        && forbid.is_none_or(|f| !s.contains(f))
}

fn parse_cloud_location(sc: EndpointScheme, url: &Url) -> Result<CloudLocation> {
    let bad = |m: String| TransferError::InvalidUri(m);
    let host = if sc == EndpointScheme::Dropbox {
        match url.host_str() {
            None => "root",
            Some(h) if h.is_empty() || h.eq_ignore_ascii_case("root") => "root",
            _ => {
                return Err(bad(
                    "dropbox:// host must be empty (dropbox:///path) or 'root' (dropbox://root/path)"
                        .into(),
                ));
            }
        }
    } else {
        url.host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| bad(format!("{}:// requires a bucket/account", url.scheme())))?
    };
    let mut segs = Vec::new();
    let raw = url.path().trim_matches('/');
    if !raw.is_empty() {
        for s in raw.split('/') {
            let dec = percent_decode_utf8(s).map_err(bad)?;
            validate_single_segment(&dec)?;
            segs.push(dec);
        }
    }
    let (account, bucket, rest) = match sc {
        EndpointScheme::S3 => {
            if !valid_cloud_name(host, 63, b"-.", Some("..")) {
                return Err(bad(format!("invalid S3 bucket '{host}'")));
            }
            (None, host.to_owned(), &segs[..])
        }
        EndpointScheme::Gs => {
            if !valid_cloud_name(host, 222, b"-_.", Some("..")) {
                return Err(bad(format!("invalid GCS bucket '{host}'")));
            }
            (None, host.to_owned(), &segs[..])
        }
        EndpointScheme::Az => {
            if !valid_cloud_name(host, 24, b"", None) {
                return Err(bad(format!("invalid Azure account '{host}'")));
            }
            let Some((c, rest)) = segs.split_first() else {
                return Err(bad(
                    "az:// requires az://<account>/<container>[/<prefix>]".into()
                ));
            };
            if !valid_cloud_name(c, 63, b"-", Some("--")) {
                return Err(bad(format!("invalid Azure container '{c}'")));
            }
            (Some(host.to_owned()), c.clone(), rest)
        }
        EndpointScheme::Gdrive => {
            let drive = percent_decode_utf8(host).map_err(bad)?;
            if drive.is_empty() || drive.contains('/') || drive.chars().any(char::is_control) {
                return Err(bad("invalid gdrive:// drive identifier".into()));
            }
            (None, drive, &segs[..])
        }
        EndpointScheme::Dropbox => (None, host.to_owned(), &segs[..]),
        EndpointScheme::Box => {
            let ok = host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
            if !ok {
                return Err(bad(format!("invalid box:// folder id '{host}'")));
            }
            let id = if host.eq_ignore_ascii_case("root") {
                "0".to_owned()
            } else {
                host.to_owned()
            };
            (None, id, &segs[..])
        }
        EndpointScheme::OneDrive => {
            let dec = percent_decode_utf8(host).map_err(bad)?;
            validate_single_segment(&dec)?;
            if dec.eq_ignore_ascii_case("me") {
                (None, "me".to_owned(), &segs[..])
            } else if dec.eq_ignore_ascii_case("drives") {
                let Some((id, rest)) = segs.split_first() else {
                    return Err(bad("onedrive://drives requires a drive id".into()));
                };
                (Some("drives".to_owned()), id.clone(), rest)
            } else {
                (Some("drives".to_owned()), dec, &segs[..])
            }
        }
        _ => return Err(bad(format!("not a cloud URI: {url}"))),
    };
    Ok(CloudLocation {
        scheme: sc,
        account,
        bucket,
        prefix: rest.join("/"),
    })
}

/// Validated, normalized endpoint URI (no embedded passwords, fragments, or NULs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointUri(Url);
impl EndpointUri {
    pub fn parse(input: &str) -> Result<Self> {
        let bad = |m: &str| TransferError::InvalidUri(m.to_owned());
        if input.is_empty() || input.contains('\0') {
            return Err(bad("URI must be non-empty without NUL bytes"));
        }
        let raw_auth = raw_authority_and_path(input.trim_ascii());
        if let Some((auth, _)) = raw_auth
            && let Some((ui, _)) = auth.rsplit_once('@')
            && (ui.contains(':')
                || ui
                    .as_bytes()
                    .windows(3)
                    .any(|w| w.eq_ignore_ascii_case(b"%3a")))
        {
            return Err(bad("embedded passwords are forbidden"));
        }
        let mut url = Url::parse(input).map_err(|e| bad(&format!("{input}: {e}")))?;
        let s = url.scheme();
        let sc = s
            .parse::<EndpointScheme>()
            .map_err(|_| TransferError::UnsupportedScheme(s.to_owned()))?;
        if url.password().is_some() {
            return Err(bad("embedded passwords are forbidden"));
        }
        url.set_fragment(None);
        if sc == EndpointScheme::File {
            if !matches!(url.host_str(), None | Some("" | "localhost")) {
                return Err(bad("remote file:// hosts are forbidden"));
            }
            let dec = percent_decode_utf8(url.path()).map_err(|e| bad(&e))?;
            if !dec.starts_with('/') || dec.contains('\0') {
                return Err(bad("file:// path must be absolute without NUL"));
            }
        } else if sc.is_cloud() {
            let body = input.trim().split(['?', '#']).next().unwrap_or("");
            let Some(after) = body.split_once(':').and_then(|(_, r)| r.strip_prefix("//")) else {
                return Err(bad(&format!(
                    "{}:// requires '://' authority syntax",
                    url.scheme()
                )));
            };
            if url.cannot_be_a_base() {
                return Err(bad(&format!(
                    "{}:// requires '://' authority syntax",
                    url.scheme()
                )));
            }
            if sc != EndpointScheme::Dropbox && url.host_str().is_none_or(str::is_empty) {
                return Err(bad(&format!("{}:// requires a host", url.scheme())));
            }
            if !url.username().is_empty() || url.port().is_some() || url.query().is_some() {
                return Err(bad("cloud URI must not include userinfo, port, or query"));
            }
            if let Some((_, rp)) = after.split_once('/') {
                let rp = rp.trim_end_matches('/');
                for seg in rp.split('/').filter(|_| !rp.is_empty()) {
                    validate_single_segment(&percent_decode_utf8(seg).map_err(|e| bad(&e))?)?;
                }
            }
            if sc == EndpointScheme::Dropbox {
                if url
                    .host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case("root"))
                {
                    url.set_host(Some("")).map_err(|e| bad(&e.to_string()))?;
                }
                if url.path().is_empty() {
                    url.set_path("/");
                }
            } else if sc == EndpointScheme::Gdrive
                && let Some(h) = url.host_str()
                && percent_decode_utf8(h).is_ok_and(|d| d.eq_ignore_ascii_case("my-drive"))
                && h != "my-drive"
            {
                url.set_host(Some("my-drive"))
                    .map_err(|e| bad(&e.to_string()))?;
            }
            parse_cloud_location(sc, &url)?;
        } else if url.host_str().is_none_or(str::is_empty) {
            return Err(bad(&format!("{}:// requires a host", url.scheme())));
        }
        if sc.is_nas() {
            let (auth, raw_path) =
                raw_auth.ok_or_else(|| bad(&format!("{}:// requires authority", url.scheme())))?;
            validate_nas_uri(sc, &url, auth, raw_path)?;
            if url.path().is_empty() {
                url.set_path("/");
            }
        }
        let trimmed = url.path().trim_end_matches('/').to_owned();
        if trimmed.len() != url.path().len() {
            let root = if sc.is_cloud() && sc != EndpointScheme::Dropbox {
                ""
            } else {
                "/"
            };
            url.set_path(if trimmed.is_empty() { root } else { &trimmed });
        }
        Ok(Self(url))
    }
    /// Parse an `http(s)://` base or token URL without userinfo, query, or fragment.
    pub fn parse_http_base(input: &str) -> Result<Self> {
        let u = Self::parse(input)?;
        if !u.scheme().is_http() || !u.0.username().is_empty() || u.0.query().is_some() {
            let m = "expected http(s):// URL without userinfo or query";
            return Err(TransferError::InvalidUri(m.to_owned()));
        }
        Ok(u)
    }
    pub fn scheme(&self) -> EndpointScheme {
        self.0.scheme().parse().expect("validated scheme")
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
    pub fn cloud_location(&self) -> Result<CloudLocation> {
        parse_cloud_location(self.scheme(), &self.0)
    }
    /// Parse `box://<folder_id_or_root>[/<prefix>]` into `(folder_id, prefix)` (`root` -> `"0"`).
    pub fn box_location(&self) -> Result<(String, String)> {
        if self.scheme() != EndpointScheme::Box {
            return Err(TransferError::InvalidUri(format!("not box://: {self}")));
        }
        let loc = self.cloud_location()?;
        Ok((loc.bucket, loc.prefix))
    }
    /// Parse `onedrive://me[/<prefix>]`, `onedrive://drives/<id>[/<prefix>]`, or
    /// `onedrive://<drive_id>[/<prefix>]` into `(target, prefix)`.
    pub fn onedrive_location(&self) -> Result<(OneDriveTarget, String)> {
        if self.scheme() != EndpointScheme::OneDrive {
            return Err(TransferError::InvalidUri(format!(
                "not onedrive://: {self}"
            )));
        }
        let loc = self.cloud_location()?;
        let target = match loc.account {
            None => OneDriveTarget::Me,
            Some(_) => OneDriveTarget::Drive(loc.bucket),
        };
        Ok((target, loc.prefix))
    }
    pub fn file_path_str(&self) -> Result<String> {
        if self.scheme() != EndpointScheme::File {
            return Err(TransferError::InvalidUri(format!("not file://: {self}")));
        }
        percent_decode_utf8(self.0.path()).map_err(TransferError::InvalidUri)
    }
    pub fn sftp_location(&self) -> Result<SftpLocation> {
        if self.scheme() != EndpointScheme::Sftp {
            return Err(TransferError::InvalidUri(format!("not sftp://: {self}")));
        }
        let user = decode_nas_userinfo(&self.0)?;
        let segs = decode_nas_path_segments(self.0.path())?;
        Ok(SftpLocation {
            user,
            host: nas_host(&self.0)?,
            port: self.0.port().unwrap_or(DEFAULT_SFTP_PORT),
            path: format!("/{}", segs.join("/")),
        })
    }
    pub fn smb_location(&self) -> Result<SmbLocation> {
        if self.scheme() != EndpointScheme::Smb {
            return Err(TransferError::InvalidUri(format!("not smb://: {self}")));
        }
        let (domain, user) = parse_smb_userinfo(decode_nas_userinfo(&self.0)?.as_deref())?;
        let mut segs = decode_nas_path_segments(self.0.path())?;
        if segs.is_empty() {
            return Err(TransferError::InvalidUri(
                "smb:// requires a share name".into(),
            ));
        }
        let share = segs.remove(0);
        Ok(SmbLocation {
            domain,
            user,
            host: nas_host(&self.0)?,
            port: self.0.port().unwrap_or(DEFAULT_SMB_PORT),
            share,
            path: segs.join("/"),
        })
    }
    pub fn join_key(&self, key: &RelPath) -> Result<String> {
        let mut url = self.0.clone();
        let bad = |()| TransferError::InvalidUri(format!("cannot join onto {self}"));
        let mut segs = url.path_segments_mut().map_err(bad)?;
        segs.pop_if_empty().extend(key.components());
        drop(segs);
        Ok(url.into())
    }
    pub fn http_origin(&self) -> Option<(EndpointScheme, String, u16)> {
        let sc = self.scheme();
        let host = sc.is_http().then(|| self.0.host_str())??;
        let port = self.0.port_or_known_default()?;
        Some((sc, host.to_ascii_lowercase(), port))
    }
    pub fn nas_origin(&self) -> Option<(EndpointScheme, String, u16)> {
        let sc = self.scheme();
        let def = match sc {
            EndpointScheme::Sftp => DEFAULT_SFTP_PORT,
            EndpointScheme::Smb => DEFAULT_SMB_PORT,
            _ => return None,
        };
        let host = nas_host(&self.0).ok()?.to_ascii_lowercase();
        Some((sc, host, self.0.port().unwrap_or(def)))
    }
    pub fn split_last_segment(&self) -> Result<(Self, RelPath)> {
        let it = self.0.path_segments().into_iter().flatten();
        let segs: Vec<&str> = it.filter(|s| !s.is_empty()).collect();
        let bad = || TransferError::InvalidUri(format!("no file segment: {self}"));
        let (last, parent) = segs.split_last().ok_or_else(bad)?;
        let leaf = percent_decode_utf8(last).map_err(TransferError::InvalidUri)?;
        validate_single_segment(&leaf)?;
        let mut url = self.0.clone();
        url.set_path(&format!("/{}", parent.join("/")));
        Ok((Self::parse(url.as_str())?, RelPath(leaf)))
    }
}
str_newtype!(EndpointUri, EndpointUri::parse, as_str);

fn raw_authority_and_path(input: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = input.split_once("://")?;
    let special = matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "file"
    );
    let end = if special {
        rest.find(['/', '?', '#', '\\'])
    } else {
        rest.find(['/', '?', '#'])
    }
    .unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(end);
    let pend = tail.find(['?', '#']).unwrap_or(tail.len());
    Some((auth, &tail[..pend]))
}

fn nas_host(url: &Url) -> Result<String> {
    let raw = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| TransferError::InvalidUri(format!("{}:// requires a host", url.scheme())))?;
    let host = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    let bad_ch = |c: char| c.is_control() || c.is_whitespace() || matches!(c, ';' | '\\' | '/');
    if host.is_empty() || host.chars().any(bad_ch) {
        return Err(TransferError::InvalidUri(format!(
            "invalid {}:// host '{raw}'",
            url.scheme()
        )));
    }
    Ok(host.to_owned())
}

fn decode_nas_userinfo(url: &Url) -> Result<Option<String>> {
    let raw = url.username();
    if raw.is_empty() {
        return Ok(None);
    }
    let dec = percent_decode_utf8(raw).map_err(TransferError::InvalidUri)?;
    if dec.contains(':') {
        return Err(TransferError::InvalidUri(
            "embedded passwords are forbidden".into(),
        ));
    }
    if dec.chars().any(char::is_control) {
        return Err(TransferError::InvalidUri(
            "control characters are forbidden in URI userinfo".into(),
        ));
    }
    Ok(Some(dec))
}

fn parse_smb_userinfo(ui: Option<&str>) -> Result<(Option<String>, Option<String>)> {
    let Some(ui) = ui else {
        return Ok((None, None));
    };
    let bad = |m: &str| TransferError::InvalidUri(m.to_owned());
    if ui.contains(['/', '\\']) {
        return Err(bad("slashes are forbidden in smb:// userinfo"));
    }
    match ui.split_once(';') {
        None => Ok((None, Some(ui.to_owned()))),
        Some((dom, user)) => {
            if dom.is_empty() {
                return Err(bad("empty SMB domain in URI"));
            }
            if user.contains(';') {
                return Err(bad("invalid SMB userinfo (multiple ';')"));
            }
            let u = (!user.is_empty()).then(|| user.to_owned());
            Ok((Some(dom.to_owned()), u))
        }
    }
}

fn decode_nas_path_segments(raw_path: &str) -> Result<Vec<String>> {
    if raw_path.contains('\\') {
        return Err(TransferError::PathTraversal(
            "backslash forbidden in NAS URI path".into(),
        ));
    }
    let inner = raw_path
        .strip_prefix('/')
        .unwrap_or(raw_path)
        .trim_end_matches('/');
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split('/')
        .map(|seg| {
            let dec = percent_decode_utf8(seg).map_err(TransferError::InvalidUri)?;
            validate_single_segment(&dec)?;
            Ok(dec)
        })
        .collect()
}

fn validate_nas_uri(scheme: EndpointScheme, url: &Url, auth: &str, raw_path: &str) -> Result<()> {
    let bad = |m: &str| TransferError::InvalidUri(m.to_owned());
    if url.query().is_some() {
        return Err(bad(&format!("{}:// forbids query strings", url.scheme())));
    }
    if url.port() == Some(0) {
        return Err(bad("port must be 1..=65535"));
    }
    if let Some((ui, _)) = auth.rsplit_once('@')
        && ui.is_empty()
    {
        return Err(bad("empty userinfo in URI"));
    }
    nas_host(url)?;
    let ui = decode_nas_userinfo(url)?;
    if scheme == EndpointScheme::Smb {
        parse_smb_userinfo(ui.as_deref())?;
    }
    let segs = decode_nas_path_segments(raw_path)?;
    if scheme == EndpointScheme::Smb && segs.is_empty() {
        return Err(bad("smb:// requires a share name"));
    }
    Ok(())
}

/// Strictly percent-decode UTF-8, rejecting truncated/invalid escapes and bad UTF-8.
pub fn percent_decode_utf8(input: &str) -> std::result::Result<String, String> {
    let (bytes, mut out, mut i) = (input.as_bytes(), Vec::with_capacity(input.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3).filter(|s| s.is_ascii());
            let b = hex.and_then(|s| u8::from_str_radix(s, 16).ok());
            out.push(b.ok_or_else(|| format!("bad percent-encoding in '{input}'"))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|e| format!("invalid UTF-8 in '{input}': {e}"))
}

pub(crate) fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Reject empty, `.`, `..`, slashes, control/NUL chars, and Windows drive prefixes.
pub fn validate_single_segment(seg: &str) -> Result<()> {
    let bad = seg.is_empty() || matches!(seg, "." | "..") || seg.contains(['/', '\\']);
    if bad || seg.chars().any(char::is_control) || has_drive_prefix(seg) {
        let m = format!("unsafe segment '{seg}'");
        return Err(TransferError::PathTraversal(m));
    }
    Ok(())
}

/// Canonical, traversal-jailed forward-slash relative path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RelPath(String);
impl RelPath {
    pub fn parse(input: &str) -> Result<Self> {
        let bad = || TransferError::PathTraversal(format!("unsafe path '{input}'"));
        let ok = input.split('/').all(|s| validate_single_segment(s).is_ok());
        ok.then(|| Self(input.to_owned())).ok_or_else(bad)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
    pub fn parent_dir(&self) -> &str {
        self.0.rsplit_once('/').map_or("", |(p, _)| p)
    }
    pub fn file_name(&self) -> &str {
        self.0.rsplit_once('/').map_or(&self.0, |(_, n)| n)
    }
    pub fn stem_and_ext(&self) -> (&str, &str) {
        let n = self.file_name();
        let ok = |(s, e): &(&str, &str)| !s.is_empty() && !e.is_empty();
        n.rsplit_once('.').filter(ok).unwrap_or((n, ""))
    }
    pub fn with_numeric_suffix(&self, n: u32) -> Result<Self> {
        let ((stem, ext), p) = (self.stem_and_ext(), self.parent_dir());
        let sep = if p.is_empty() { "" } else { "/" };
        let dot = if ext.is_empty() { "" } else { "." };
        Self::parse(&format!("{p}{sep}{stem}_{n}{dot}{ext}"))
    }
}
str_newtype!(RelPath, RelPath::parse, as_str);

pub type EntryFingerprint = (Option<u64>, Option<i64>, Option<String>);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EntryMeta {
    #[serde(alias = "name")]
    pub key: String,
    #[serde(alias = "size")]
    pub size_bytes: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub etag: Option<String>,
    pub blake3: Option<AssetId>,
}
impl EntryMeta {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            ..Default::default()
        }
    }
    pub fn fingerprint(&self) -> EntryFingerprint {
        (self.size_bytes, self.mtime_ns, self.etag.clone())
    }
    pub fn has_fingerprint(&self) -> bool {
        self.fingerprint() != (None, None, None) || self.blake3.is_some()
    }
}

pub fn parse_capture_date(s: &str) -> Option<NaiveDate> {
    let p = s.trim().get(..10)?;
    let d = NaiveDate::parse_from_str(p, "%Y:%m:%d");
    d.or_else(|_| NaiveDate::parse_from_str(p, "%Y-%m-%d")).ok()
}
pub fn date_from_unix_ns(ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ns).date_naive()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureMeta {
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub capture_time: Option<String>,
    pub date: Option<NaiveDate>,
}
impl CaptureMeta {
    pub fn camera_label(&self) -> Option<&str> {
        let it = [self.camera_model.as_deref(), self.camera_make.as_deref()];
        let mut it = it.into_iter().flatten().map(str::trim);
        it.find(|s| !s.is_empty())
    }
    pub fn resolved_date(&self) -> Option<NaiveDate> {
        let t = self.capture_time.as_deref();
        self.date.or_else(|| parse_capture_date(t?))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchEventKind {
    Created,
    Modified,
    Removed,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchEvent {
    pub source: EndpointUri,
    pub kind: WatchEventKind,
    pub entry: EntryMeta,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionPolicy {
    #[default]
    SkipIfSameHash,
    AutoSuffix,
    Overwrite,
    Fail,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    #[default]
    Copy,
    Move,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Committed,
    Skipped,
    Failed,
}
impl TransferStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
    pub const fn is_done(self) -> bool {
        matches!(self, Self::Committed | Self::Skipped)
    }
}
serde_from_str!(EndpointScheme => "scheme", TransferStatus => "status");
serde_from_str!(CollisionPolicy => "collision");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedDest {
    pub endpoint: EndpointUri,
    pub dest_key: RelPath,
    pub hash_pending: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTransfer {
    pub source_entry: EntryMeta,
    pub sequence: u64,
    pub destinations: Vec<PlannedDest>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    IgnoredByGlob,
    AlreadyCompleted,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedSkip {
    pub key: String,
    pub reason: SkipReason,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferPlan {
    pub source: EndpointUri,
    pub mode: TransferMode,
    pub items: Vec<PlannedTransfer>,
    pub skipped: Vec<PlannedSkip>,
    pub total_known_bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferRecord {
    pub source_uri: EndpointUri,
    pub source: EntryMeta,
    #[serde(flatten)]
    pub outcome: DestTransferOutcome,
    pub blake3: Option<AssetId>,
    pub attempts: u32,
    pub updated_at_ns: i64,
}
impl TransferRecord {
    /// True only when done, `e` carries at least one fingerprint, and all match.
    pub fn is_completed_for(&self, e: &EntryMeta) -> bool {
        let h_ok = e.blake3.is_none_or(|h| self.blake3 == Some(h));
        let fp_ok = e.has_fingerprint() && self.source.fingerprint() == e.fingerprint();
        self.outcome.status.is_done() && h_ok && fp_ok
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestTransferOutcome {
    pub dest_uri: EndpointUri,
    pub dest_key: Option<RelPath>,
    pub status: TransferStatus,
    pub bytes_written: u64,
    pub retryable: bool,
    pub error: Option<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMethod {
    Stream,
    Striped,
    KernelCopy,
    BufferedFallback,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportStats {
    pub slab_reuses: u64,
    pub peak_in_use_bytes: u64,
    pub total_allocated_bytes: u64,
    pub bytes_granted: u64,
    pub ops_granted: u64,
    pub rate_waits: u64,
    pub rate_wait_ns: u64,
    pub kernel_copies: u64,
    pub buffered_fallbacks: u64,
    pub striped_reads: u64,
    pub streamed_reads: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferReport {
    pub source_key: String,
    pub bytes_read: u64,
    pub blake3: Option<AssetId>,
    pub source_removed: bool,
    pub ignored: bool,
    pub header_probed: bool,
    pub method: Option<TransferMethod>,
    pub destinations: Vec<DestTransferOutcome>,
    pub error: Option<String>,
}
impl FileTransferReport {
    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.destinations.iter().all(|d| d.status.is_done())
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTransferReport {
    pub files: Vec<FileTransferReport>,
    pub files_succeeded: usize,
    pub files_failed: usize,
    pub files_ignored: usize,
    pub total_bytes_read: u64,
    pub stats: TransportStats,
}
impl BatchTransferReport {
    pub fn from_files(files: Vec<FileTransferReport>) -> Self {
        let mut r = Self::default();
        for f in &files {
            match (f.ignored, f.is_ok()) {
                (true, _) => r.files_ignored += 1,
                (false, true) => r.files_succeeded += 1,
                (false, false) => r.files_failed += 1,
            }
            r.total_bytes_read = r.total_bytes_read.saturating_add(f.bytes_read);
            match f.method {
                Some(TransferMethod::Stream) => r.stats.streamed_reads += 1,
                Some(TransferMethod::Striped) => r.stats.striped_reads += 1,
                Some(TransferMethod::KernelCopy) => r.stats.kernel_copies += 1,
                Some(TransferMethod::BufferedFallback) => r.stats.buffered_fallbacks += 1,
                None => {}
            }
        }
        r.files = files;
        r
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSummary {
    pub seen_entries: u64,
    pub committed: u64,
    pub skipped: u64,
    pub failed: u64,
    pub retryable_failed: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum TransferError {
    #[error("invalid endpoint URI: {0}")]
    InvalidUri(String),
    #[error("unsupported endpoint scheme: {0}")]
    UnsupportedScheme(String),
    #[error("path traversal rejected: {0}")]
    PathTraversal(String),
    #[error("invalid path template: {0}")]
    InvalidTemplate(String),
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("destination collision: {0}")]
    Collision(String),
    #[error("object not found: {0}")]
    NotFound(String),
    #[error("byte count mismatch: {0}")]
    SizeMismatch(String),
    #[error("blake3 digest mismatch: {0}")]
    DigestMismatch(String),
    #[error("remote endpoint does not support byte-range requests: {0}")]
    RangeUnsupported(String),
    #[error("remote ETag changed: {0}")]
    EtagChanged(String),
    #[error("HTTP {0}: {1}")]
    Http(u16, String),
    #[error("I/O error: {0}")]
    Io(String, bool),
    #[error("journal error: {0}")]
    Journal(String),
    #[error("watcher error: {0}")]
    Watcher(String),
    #[error("operation not supported: {0}")]
    Unsupported(String),
    #[error("transfer cancelled: {0}")]
    Cancelled(String),
}
impl TransferError {
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Io(_, r) => *r,
            Self::Http(s, _) => *s == 408 || *s == 429 || *s >= 500,
            Self::SizeMismatch(_) | Self::EtagChanged(_) => true,
            _ => false,
        }
    }
}

/// Redacts embedded userinfo passwords and password query parameters from an endpoint URI.
pub fn redact_uri_credentials(raw: &str) -> String {
    if !raw.chars().any(char::is_whitespace)
        && let Ok(mut parsed) = Url::parse(raw)
        && !parsed.cannot_be_a_base()
    {
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("__MUDROOM_REDACTED__"));
        }
        let has_pw_query = parsed
            .query_pairs()
            .any(|(k, _)| k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("pass"));
        if has_pw_query {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .map(|(k, v)| {
                    if k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("pass") {
                        (k.into_owned(), "__MUDROOM_REDACTED__".to_owned())
                    } else {
                        (k.into_owned(), v.into_owned())
                    }
                })
                .collect();
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
        }
        return parsed
            .to_string()
            .replace("__MUDROOM_REDACTED__", "[REDACTED]");
    }
    scrub_uri_fallback(raw)
}

/// Returns `true` when `raw` carries an embedded password in userinfo or `password`/`pass` query params.
pub fn uri_has_inline_password(raw: &str) -> bool {
    if !raw.chars().any(char::is_whitespace)
        && let Ok(parsed) = Url::parse(raw)
        && !parsed.cannot_be_a_base()
    {
        return parsed.password().is_some()
            || parsed.query_pairs().any(|(k, _)| {
                k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("pass")
            });
    }
    false
}

/// Strips any embedded userinfo password or `password`/`pass` query params cleanly so persisted
/// remote URIs can be re-parsed without placeholder `[REDACTED]` credentials.
pub fn strip_uri_credentials(raw: &str) -> String {
    if !raw.chars().any(char::is_whitespace)
        && let Ok(mut parsed) = Url::parse(raw)
        && !parsed.cannot_be_a_base()
    {
        let _ = parsed.set_password(None);
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("password") && !k.eq_ignore_ascii_case("pass"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if pairs.is_empty() {
            parsed.set_query(None);
        } else {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
        }
        return parsed.to_string();
    }
    redact_uri_credentials(raw)
}

fn scrub_uri_fallback(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(scheme_end) = rest.find("://") {
        let auth_start = scheme_end + 3;
        out.push_str(&rest[..auth_start]);
        let after = &rest[auth_start..];
        if after.starts_with('/') {
            rest = after;
            continue;
        }
        let span_end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '?' | '#' | ')' | ']'))
            .unwrap_or(after.len());
        let span = &after[..span_end];
        if let Some((userinfo, host_and_path)) = span.rsplit_once('@') {
            let looks_like_userinfo = userinfo.contains(':') || !userinfo.contains('/');
            if looks_like_userinfo {
                if let Some((user, _)) = userinfo.split_once(':') {
                    out.push_str(user);
                    out.push_str(":[REDACTED]@");
                } else {
                    out.push_str("[REDACTED]@");
                }
                out.push_str(host_and_path);
            } else {
                out.push_str(span);
            }
        } else {
            out.push_str(span);
        }
        rest = &after[span_end..];
    }
    out.push_str(rest);
    scrub_query_password_params(&out)
}

fn scrub_query_password_params(input: &str) -> String {
    let mut out = input.to_owned();
    for key in ["password=", "pass="] {
        let mut next = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(idx) = find_ascii_ci_at_param(rest, key) {
            let split = idx + key.len();
            next.push_str(&rest[..split]);
            let after = &rest[split..];
            let end = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '&' | '"' | '\'' | '#' | ')' | ']')
                })
                .unwrap_or(after.len());
            if end > 0 {
                next.push_str("[REDACTED]");
            }
            rest = &after[end..];
        }
        next.push_str(rest);
        out = next;
    }
    out
}

fn find_ascii_ci_at_param(haystack: &str, key: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = key.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).enumerate().position(|(i, w)| {
        w.eq_ignore_ascii_case(n)
            && haystack.is_char_boundary(i)
            && (i == 0 || matches!(h[i - 1], b'?' | b'&' | b';'))
    })
}

fn check_clean_id(label: &str, raw: &str, max_bytes: usize) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TransferError::InvalidConfig(format!(
            "{label} must not be empty"
        )));
    }
    if trimmed.len() > max_bytes {
        return Err(TransferError::InvalidConfig(format!(
            "{label} exceeds {max_bytes} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(TransferError::InvalidConfig(format!(
            "{label} contains control characters"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Stable identifier for a registered storage Location in `I/O` / `Library` state.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LocationId(String);

impl LocationId {
    pub fn parse(raw: &str) -> Result<Self> {
        check_clean_id("location_id", raw, 128).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Derives a deterministic `LocationId` from a redacted URI string.
    pub fn from_uri(uri: &EndpointUri) -> Self {
        let hash = blake3::hash(redact_uri_credentials(uri.as_str()).as_bytes());
        let hex = hash.to_hex();
        Self(format!("loc-{}", &hex[..16]))
    }
}
str_newtype!(LocationId, LocationId::parse, as_str);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationKind {
    #[default]
    LocalDisk,
    RemovableMedia,
    Nas,
    Cloud,
    Http,
}

impl LocationKind {
    pub const fn from_scheme(scheme: EndpointScheme) -> Self {
        match scheme {
            EndpointScheme::File => Self::LocalDisk,
            EndpointScheme::Smb | EndpointScheme::Sftp => Self::Nas,
            EndpointScheme::Http | EndpointScheme::Https => Self::Http,
            EndpointScheme::S3
            | EndpointScheme::Gs
            | EndpointScheme::Az
            | EndpointScheme::Gdrive
            | EndpointScheme::Dropbox
            | EndpointScheme::Box
            | EndpointScheme::OneDrive => Self::Cloud,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalDisk => "local_disk",
            Self::RemovableMedia => "removable_media",
            Self::Nas => "nas",
            Self::Cloud => "cloud",
            Self::Http => "http",
        }
    }
}
serde_from_str!(LocationKind => "location_kind");

/// Location-level CRUD role (distinct from per-asset [`crate::LocationRole`] artifact roles).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationUsageRole {
    SourceOnly,
    #[default]
    WorkingStore,
    Archive,
    Mirror,
}

impl LocationUsageRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SourceOnly => "source_only",
            Self::WorkingStore => "working_store",
            Self::Archive => "archive",
            Self::Mirror => "mirror",
        }
    }
}
serde_from_str!(LocationUsageRole => "location_usage_role");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReachabilityState {
    Online {
        latency_ms: Option<u32>,
        free_bytes: Option<u64>,
        checked_at_ms: i64,
    },
    Offline {
        last_seen_ms: Option<i64>,
        reason: String,
    },
    Degraded {
        latency_ms: u32,
        error: String,
    },
    AuthNeeded {
        hint: String,
    },
}

impl ReachabilityState {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Online { .. } => "online",
            Self::Offline { .. } => "offline",
            Self::Degraded { .. } => "degraded",
            Self::AuthNeeded { .. } => "auth_needed",
        }
    }
}

/// Persistent named storage Location record stored inside `Library` (`location_registry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationRecord {
    pub id: LocationId,
    pub name: String,
    pub kind: LocationKind,
    pub redacted_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_identity: Option<String>,
    #[serde(default)]
    pub role: LocationUsageRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_binding: Option<String>,
    pub reachability: ReachabilityState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_online_ms: Option<i64>,
    #[serde(default)]
    pub indexed_file_count: u64,
    #[serde(default)]
    pub indexed_total_bytes: u64,
}

impl LocationRecord {
    pub fn validate(&mut self) -> Result<()> {
        self.name = check_clean_id("location.name", &self.name, 256)?;
        self.redacted_uri = redact_uri_credentials(self.redacted_uri.trim());
        if self.redacted_uri.is_empty() {
            return Err(TransferError::InvalidConfig(
                "location.redacted_uri must not be empty".into(),
            ));
        }
        if let Some(ref auth) = self.auth_binding {
            let trimmed = check_clean_id("location.auth_binding", auth, 128)?;
            if trimmed.contains("://") || trimmed.contains('=') || trimmed.contains(' ') {
                return Err(TransferError::InvalidConfig(
                    "location.auth_binding must be an env var name or keychain alias, not a secret or URI".into(),
                ));
            }
            self.auth_binding = Some(trimmed);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationPresence {
    #[default]
    PresentLastScan,
    MissingOnLastScan,
    Tombstoned,
    PendingUpload,
    Unverified,
}

impl LocationPresence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PresentLastScan => "present_last_scan",
            Self::MissingOnLastScan => "missing_on_last_scan",
            Self::Tombstoned => "tombstoned",
            Self::PendingUpload => "pending_upload",
            Self::Unverified => "unverified",
        }
    }
}
serde_from_str!(LocationPresence => "location_presence");

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LocationTrust {
    #[default]
    Trusted,
    SemiTrusted,
    Untrusted,
    Dead,
}

impl LocationTrust {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::SemiTrusted => "semi_trusted",
            Self::Untrusted => "untrusted",
            Self::Dead => "dead",
        }
    }

    pub const fn is_non_dead(self) -> bool {
        !matches!(self, Self::Dead)
    }
}
serde_from_str!(LocationTrust => "location_trust");

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LocationWanted {
    Full,
    Partial {
        query: String,
    },
    #[default]
    Manual,
}

impl LocationWanted {
    pub fn validate(&self) -> Result<()> {
        if let Self::Partial { query } = self {
            let _ = check_clean_id("location_def.wanted.query", query, 2048)?;
        }
        Ok(())
    }
}

const fn default_location_min_copies() -> u32 {
    1
}

/// Synced storage location definition (`LocationDef`), keyed by stable `LocationId`.
///
/// Device-local mount paths stay in `config.toml` (`[library.location_aliases]`) and `local.sqlite`
/// so remounting or moving a drive on one machine emits zero CRDT events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationDef {
    pub location_id: LocationId,
    pub label: String,
    #[serde(default)]
    pub kind: LocationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_actor: Option<String>,
    #[serde(default)]
    pub role: LocationUsageRole,
    #[serde(default)]
    pub trust: LocationTrust,
    #[serde(default)]
    pub wanted: LocationWanted,
    #[serde(default = "default_location_min_copies")]
    pub min_copies: u32,
    #[serde(default)]
    pub retired: bool,
}

impl LocationDef {
    pub fn validate(&mut self) -> Result<()> {
        self.label = check_clean_id("location_def.label", &self.label, 256)?;
        if let Some(ref vol) = self.volume_identity {
            let norm = normalize_volume_identity(vol).ok_or_else(|| {
                TransferError::InvalidConfig(
                    "location_def.volume_identity must be non-empty without control characters"
                        .into(),
                )
            })?;
            self.volume_identity = Some(norm);
        }
        if let Some(ref uri) = self.canonical_uri {
            let trimmed = uri.trim();
            if trimmed.is_empty() {
                self.canonical_uri = None;
            } else {
                let norm = normalize_location_uri_prefix(trimmed)?;
                self.canonical_uri = Some(redact_uri_credentials(&norm));
            }
        }
        if let Some(ref owner) = self.owner_actor {
            self.owner_actor = Some(check_clean_id("location_def.owner_actor", owner, 128)?);
        }
        self.wanted.validate()?;
        if self.min_copies > 100 {
            return Err(TransferError::InvalidConfig(
                "location_def.min_copies must be <= 100".into(),
            ));
        }
        Ok(())
    }

    pub const fn is_non_dead(&self) -> bool {
        !self.retired && self.trust.is_non_dead()
    }
}

/// Synced availability state of a single physical replica `(asset_id, location_id, rel_path)`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReplicaPresence {
    #[default]
    Present,
    PresentLastScan,
    Missing,
    Dead,
}

impl ReplicaPresence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::PresentLastScan => "present_last_scan",
            Self::Missing => "missing",
            Self::Dead => "dead",
        }
    }

    pub const fn is_available(self) -> bool {
        matches!(self, Self::Present | Self::PresentLastScan)
    }

    pub const fn is_alive(self) -> bool {
        !matches!(self, Self::Dead)
    }
}
serde_from_str!(ReplicaPresence => "replica_presence");

/// Unique per-asset key identifying a synced physical replica `(location_id, rel_path)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReplicaKey {
    pub location_id: LocationId,
    pub rel_path: RelPath,
}

/// Synced per-copy replica ledger entry keyed by `(asset_id, location_id, rel_path)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaState {
    #[serde(default)]
    pub role: crate::LocationRole,
    #[serde(default)]
    pub presence: ReplicaPresence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<RelPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_path: Option<RelPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_blake3: Option<AssetId>,
}

impl ReplicaState {
    pub fn validate(&self) -> Result<()> {
        if self.role == crate::LocationRole::PreviewCache {
            return Err(TransferError::InvalidConfig(
                "replica role cannot be preview_cache (local cache only)".into(),
            ));
        }
        if let Some(ref vb) = self.verified_by {
            let _ = check_clean_id("replica.verified_by", vb, 128)?;
        }
        Ok(())
    }
}

/// Offline-browsable file/path inventory entry persisted in `location_index`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedFileRecord {
    pub location_id: LocationId,
    pub rel_path: RelPath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<AssetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_path: Option<RelPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_blake3: Option<AssetId>,
    #[serde(default)]
    pub presence: LocationPresence,
    pub last_seen_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoBackendKind {
    TransportBundle,
    SqliteReplica,
}

impl RepoBackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TransportBundle => "transport_bundle",
            Self::SqliteReplica => "sqlite_replica",
        }
    }
}
serde_from_str!(RepoBackendKind => "repo_backend_kind");

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoRole {
    PrimaryHub,
    #[default]
    ReadWriteMirror,
    ReadOnlyMirror,
}

impl RepoRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrimaryHub => "primary_hub",
            Self::ReadWriteMirror => "read_write_mirror",
            Self::ReadOnlyMirror => "read_only_mirror",
        }
    }
}
serde_from_str!(RepoRole => "repo_role");

/// Named Git-model Library remote (`origin`, `nas-mirror`, etc.) persisted in `repo_remotes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRemote {
    pub name: String,
    pub catalog_id: String,
    pub kind: RepoBackendKind,
    pub redacted_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_env: Option<String>,
    #[serde(default)]
    pub role: RepoRole,
    #[serde(default)]
    pub auto_sync: bool,
    #[serde(default = "default_repo_priority")]
    pub priority: u16,
}

const fn default_repo_priority() -> u16 {
    100
}

impl RepoRemote {
    pub fn validate(&mut self) -> Result<()> {
        self.name = check_clean_id("repo_remote.name", &self.name, 128)?;
        self.catalog_id = check_clean_id("repo_remote.catalog_id", &self.catalog_id, 128)?;
        let raw = self.redacted_uri.trim();
        if raw.is_empty() {
            return Err(TransferError::InvalidConfig(
                "repo_remote.redacted_uri must not be empty".into(),
            ));
        }
        self.redacted_uri = redact_uri_credentials(raw);
        if let Some(ref env_name) = self.auth_env {
            let trimmed = env_name.trim();
            crate::schema::validate_env_name(trimmed)?;
            self.auth_env = Some(trimmed.to_owned());
        }
        Ok(())
    }
}

/// Stable identifier for a persisted Watcher specification.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct WatcherId(String);

impl WatcherId {
    pub fn parse(raw: &str) -> Result<Self> {
        check_clean_id("watcher_id", raw, 128).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
str_newtype!(WatcherId, WatcherId::parse, as_str);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatcherTriggerMode {
    OnMount,
    #[default]
    Continuous,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestFilterMode {
    #[default]
    QueueHumanFilter,
    Immediate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherSource {
    pub location_id: LocationId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subpath: Option<RelPath>,
}

/// Persisted Watcher specification stored in `watcher_specs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherSpec {
    pub id: WatcherId,
    pub name: String,
    pub enabled: bool,
    pub sources: Vec<WatcherSource>,
    #[serde(default)]
    pub trigger_mode: WatcherTriggerMode,
    #[serde(default)]
    pub filter_mode: IngestFilterMode,
    pub quiescence_ms: u64,
    pub poll_interval_ms: u64,
    pub emit_initial: bool,
    #[serde(default)]
    pub mode: TransferMode,
    pub dest_location_ids: Vec<LocationId>,
    #[serde(default)]
    pub path_transform: crate::PathTransformConfig,
    #[serde(default = "default_true")]
    pub stamp_ingest_tags: bool,
    #[serde(default)]
    pub resource_preset: crate::ResourcePreset,
}

const fn default_true() -> bool {
    true
}

impl WatcherSpec {
    pub fn validate(&mut self) -> Result<()> {
        self.name = check_clean_id("watcher.name", &self.name, 256)?;
        if self.sources.is_empty() {
            return Err(TransferError::InvalidConfig(
                "watcher.sources must not be empty".into(),
            ));
        }
        if self.dest_location_ids.is_empty() {
            return Err(TransferError::InvalidConfig(
                "watcher.dest_location_ids must not be empty".into(),
            ));
        }
        crate::PathTransform::compile(self.path_transform.clone())?;
        Ok(())
    }
}

/// Committed destination record emitted by `mudroom-io` for `io <-> catalog` reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedTransferDest {
    pub dest_uri: EndpointUri,
    pub dest_key: RelPath,
    pub bytes_written: u64,
    pub status: TransferStatus,
}

/// Single-file commit payload emitted by `mudroom-io::TransportEngine` after `blake3` verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedTransfer {
    pub source_uri: EndpointUri,
    pub source_key: RelPath,
    pub mode: TransferMode,
    pub asset_id: AssetId,
    pub byte_len: u64,
    pub mtime_ns: Option<i64>,
    pub source_removed: bool,
    pub capture: Option<CaptureMeta>,
    pub destinations: Vec<CommittedTransferDest>,
    pub committed_at_ms: i64,
}

/// Normalizes an OS volume UUID / volume label into a canonical comparison string.
pub fn normalize_volume_identity(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(rest) = lowered.strip_prefix("uuid:") {
        let rest = rest.trim();
        return (!rest.is_empty()).then(|| format!("uuid:{rest}"));
    }
    Some(lowered)
}

/// Normalizes a local mount path or endpoint URI prefix (collapsing trailing slashes).
pub fn normalize_location_uri_prefix(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TransferError::InvalidUri(
            "location prefix must not be empty".into(),
        ));
    }
    let ep = if trimmed.contains("://") {
        EndpointUri::parse(trimmed)?
    } else {
        let norm = trimmed.replace('\\', "/");
        EndpointUri::parse(&format!("file://{norm}"))?
    };
    let s = ep.as_str();
    if s == "file:///" {
        Ok("file:///".to_owned())
    } else {
        Ok(s.trim_end_matches('/').to_owned())
    }
}

/// Preview/original residency tier in `ReadThroughMediaCache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheTier {
    EmbeddedPreview,
    #[serde(rename = "smart_proxy_512", alias = "smart_proxy512")]
    SmartProxy512,
    #[serde(rename = "smart_proxy_2048", alias = "smart_proxy2048")]
    SmartProxy2048,
    FullOriginal,
}

impl CacheTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EmbeddedPreview => "embedded_preview",
            Self::SmartProxy512 => "smart_proxy_512",
            Self::SmartProxy2048 => "smart_proxy_2048",
            Self::FullOriginal => "full_original",
        }
    }

    pub const fn ext(self) -> &'static str {
        match self {
            Self::EmbeddedPreview => "emb.jpg",
            Self::SmartProxy512 => "p512.jpg",
            Self::SmartProxy2048 => "p2048.jpg",
            Self::FullOriginal => "orig",
        }
    }
}
serde_from_str!(CacheTier => "cache_tier");

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CacheSlotState {
    #[default]
    Absent,
    Cached {
        bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        cached_at_ms: i64,
    },
    Pinned {
        bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        cached_at_ms: i64,
    },
    Streaming {
        pct: u8,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheResidency {
    pub embedded_preview: CacheSlotState,
    pub smart_proxy_512: CacheSlotState,
    pub smart_proxy_2048: CacheSlotState,
    pub full_original: CacheSlotState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadThroughCacheStatus {
    pub cache_root: String,
    pub max_bytes: u64,
    pub used_bytes: u64,
    pub pinned_bytes: u64,
    pub entry_count: usize,
    pub pinned_count: usize,
    pub pending_uploads: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalUploadStatus {
    #[default]
    Pending,
    InFlight,
    Completed,
    Failed,
}

impl WalUploadStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InFlight => "in_flight",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}
serde_from_str!(WalUploadStatus => "wal_upload_status");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalUploadRecord {
    pub id: String,
    pub source_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<AssetId>,
    pub dest_uri: EndpointUri,
    pub dest_key: RelPath,
    #[serde(default)]
    pub collision: CollisionPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_blake3: Option<AssetId>,
    #[serde(default)]
    pub status: WalUploadStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncHealth {
    Synced,
    Ahead,
    Behind,
    Diverged,
    Offline,
    AuthNeeded,
    Error,
}

impl SyncHealth {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Ahead => "ahead",
            Self::Behind => "behind",
            Self::Diverged => "diverged",
            Self::Offline => "offline",
            Self::AuthNeeded => "auth_needed",
            Self::Error => "error",
        }
    }
}
serde_from_str!(SyncHealth => "sync_health");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSyncStatus {
    pub remote_name: String,
    pub redacted_uri: String,
    pub role: RepoRole,
    pub auto_sync: bool,
    pub ahead_events: usize,
    pub behind_events: usize,
    pub health: SyncHealth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WatcherRunState {
    Active,
    Paused,
    WaitingForLocation,
    AwaitingFilter,
    Draining,
    Error { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedFilterCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_id: Option<LocationId>,
    pub source_uri: EndpointUri,
    pub entry: EntryMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watcher_id: Option<WatcherId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiSourceFileReport {
    pub source_uri: EndpointUri,
    pub source_key: String,
    pub bytes_read: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<AssetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deduplicated_from: Option<(EndpointUri, String)>,
    pub source_removed: bool,
    pub ignored: bool,
    pub header_probed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<TransferMethod>,
    pub destinations: Vec<DestTransferOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl MultiSourceFileReport {
    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.destinations.iter().all(|d| d.status.is_done())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiSourceTransferReport {
    pub sources_scanned: usize,
    pub unique_blobs_transferred: usize,
    pub deduped_duplicates: usize,
    pub files_succeeded: usize,
    pub files_failed: usize,
    pub files_ignored: usize,
    pub total_bytes_read: u64,
    pub total_dest_bytes_written: u64,
    pub files: Vec<MultiSourceFileReport>,
    pub stats: TransportStats,
}

impl MultiSourceTransferReport {
    pub fn from_files(
        sources_scanned: usize,
        files: Vec<MultiSourceFileReport>,
        stats: TransportStats,
    ) -> Self {
        let mut rep = Self {
            sources_scanned,
            stats,
            ..Default::default()
        };
        for f in &files {
            match (f.ignored, f.is_ok()) {
                (true, _) => rep.files_ignored += 1,
                (false, true) => {
                    rep.files_succeeded += 1;
                    if f.deduplicated_from.is_some() {
                        rep.deduped_duplicates += 1;
                    } else if !f.destinations.is_empty() {
                        rep.unique_blobs_transferred += 1;
                    }
                }
                (false, false) => rep.files_failed += 1,
            }
            rep.total_bytes_read = rep.total_bytes_read.saturating_add(f.bytes_read);
            for d in &f.destinations {
                rep.total_dest_bytes_written =
                    rep.total_dest_bytes_written.saturating_add(d.bytes_written);
            }
        }
        rep.files = files;
        rep
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiSourcePlannedItem {
    pub source_uri: EndpointUri,
    pub source_entry: EntryMeta,
    pub destinations: Vec<PlannedDest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deduplicated_from: Option<(EndpointUri, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiSourceTransferPlan {
    pub sources: Vec<EndpointUri>,
    pub mode: TransferMode,
    pub items: Vec<MultiSourcePlannedItem>,
    pub skipped: Vec<PlannedSkip>,
    pub total_known_bytes: u64,
}

/// Maximum UTF-8 byte length of a synced [`WorkspaceDoc::payload_json`] (`256 KiB`).
pub const MAX_WORKSPACE_DOC_BYTES: usize = 256 * 1024;

const fn default_workspace_doc_schema_version() -> u32 {
    1
}

/// Validates a `WorkspaceDoc` namespace or document ID (`1..=128` bytes, no path traversal or control chars).
pub fn validate_workspace_doc_part(field: &str, raw: &str, is_namespace: bool) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed != raw {
        return Err(TransferError::InvalidConfig(format!(
            "{field} must not have leading or trailing whitespace"
        )));
    }
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(TransferError::InvalidConfig(format!(
            "{field} must be 1..=128 bytes"
        )));
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(TransferError::InvalidConfig(format!(
            "{field} contains forbidden path or control characters"
        )));
    }
    if is_namespace
        && !trimmed.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    {
        return Err(TransferError::InvalidConfig(format!(
            "{field} must use lowercase ASCII [a-z0-9._-]"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Rejects embedded URI credentials, secret query parameters, private keys, or bearer tokens
/// inside an opaque `WorkspaceDoc` JSON string without coupling to UI schemas.
pub fn validate_workspace_doc_secret_free(raw: &str) -> Result<()> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("-----begin ") && lower.contains("private key-----") {
        return Err(TransferError::InvalidConfig(
            "workspace_doc payload must not contain private keys".into(),
        ));
    }
    for (idx, _) in lower.match_indices("bearer ") {
        let prefix = &lower[..idx];
        let trimmed = prefix.trim_end();
        let before_val_quote = trimmed.trim_end_matches(['"', '\'']).trim_end();
        let in_auth_ctx = before_val_quote
            .strip_suffix(':')
            .map(str::trim_end)
            .is_some_and(|key| {
                let k = key.trim_end_matches(['"', '\'']);
                k.ends_with("authorization")
                    && k[..k.len() - "authorization".len()]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            });
        let after = raw[idx + "bearer ".len()..].trim_start();
        let is_redacted = after
            .get(.."[REDACTED]".len())
            .is_some_and(|p| p.eq_ignore_ascii_case("[REDACTED]"))
            && after["[REDACTED]".len()..]
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']'));
        let tok = after
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ']'))
            .next()
            .unwrap_or("");
        let looks_like_token = tok.len() >= 16
            && tok.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'=')
            });
        if !tok.is_empty() && !is_redacted && (in_auth_ctx || looks_like_token) {
            return Err(TransferError::InvalidConfig(
                "workspace_doc payload must not contain bearer tokens".into(),
            ));
        }
    }
    for token in raw.split(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '{' | '}' | '[' | ']' | '<' | '>')
    }) {
        if token.contains("://") && uri_has_inline_password(token) {
            return Err(TransferError::InvalidConfig(
                "workspace_doc payload must not contain inline URI passwords".into(),
            ));
        }
        if let Some((_, qf)) = token.split_once('?') {
            let q = qf.split('#').next().unwrap_or("");
            for pair in q.split(['&', ';']) {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                let kl = k.trim().to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "password"
                        | "pass"
                        | "token"
                        | "access_token"
                        | "refresh_token"
                        | "api_key"
                        | "apikey"
                        | "sig"
                        | "signature"
                        | "sas"
                        | "secret"
                        | "client_secret"
                        | "x-amz-signature"
                        | "x-amz-security-token"
                        | "x-amz-credential"
                        | "x-goog-signature"
                        | "x-goog-credential"
                ) && !v.is_empty()
                    && !v.eq_ignore_ascii_case("[REDACTED]")
                    && !v.eq_ignore_ascii_case("%5BREDACTED%5D")
                {
                    return Err(TransferError::InvalidConfig(
                        "workspace_doc payload must not contain secret URI query parameters".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Composite CRDT key for a schema-opaque [`WorkspaceDoc`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WorkspaceDocKey {
    pub namespace: String,
    pub doc_id: String,
}

impl WorkspaceDocKey {
    pub fn new(namespace: impl Into<String>, doc_id: impl Into<String>) -> Result<Self> {
        let key = Self {
            namespace: namespace.into(),
            doc_id: doc_id.into(),
        };
        key.validate()?;
        Ok(key)
    }

    pub fn validate(&self) -> Result<()> {
        let _ = validate_workspace_doc_part("workspace_doc.namespace", &self.namespace, true)?;
        let _ = validate_workspace_doc_part("workspace_doc.doc_id", &self.doc_id, false)?;
        Ok(())
    }
}

/// Schema-opaque, namespaced LWW workspace document synced across devices in `Library`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDoc {
    pub namespace: String,
    pub doc_id: String,
    #[serde(default = "default_workspace_doc_schema_version")]
    pub schema_version: u32,
    pub payload_json: String,
}

impl WorkspaceDoc {
    pub fn key(&self) -> WorkspaceDocKey {
        WorkspaceDocKey {
            namespace: self.namespace.clone(),
            doc_id: self.doc_id.clone(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.key().validate()?;
        if self.schema_version == 0 {
            return Err(TransferError::InvalidConfig(
                "workspace_doc.schema_version must be >= 1".into(),
            ));
        }
        if self.payload_json.trim().is_empty() {
            return Err(TransferError::InvalidConfig(
                "workspace_doc.payload_json must not be empty".into(),
            ));
        }
        if self.payload_json.len() > MAX_WORKSPACE_DOC_BYTES {
            return Err(TransferError::InvalidConfig(format!(
                "workspace_doc.payload_json of {} bytes exceeds {MAX_WORKSPACE_DOC_BYTES} byte limit",
                self.payload_json.len()
            )));
        }
        validate_workspace_doc_secret_free(&self.payload_json)?;
        Ok(())
    }
}
