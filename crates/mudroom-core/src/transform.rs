use std::collections::BTreeSet;

use chrono::{Datelike, NaiveDate};
use globset::{Glob, GlobMatcher, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::domain::*;

pub const DEFAULT_TEMPLATE: &str = "{src_dir}/{stem}.{ext}";
pub const PENDING_BLAKE3_8: &str = "00000000";
pub const MAX_COLLISION_SUFFIX: u32 = 100_000;
const EXIF_VARS: &[&str] = &["yyyy", "mm", "dd", "camera"];
const OTHER_VARS: &[&str] = &["src_dir", "stem", "ext", "ext_lower", "blake3_8", "seq"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransformTarget {
    #[default]
    Stem,
    Camera,
    SrcDir,
    Path,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TextTransform {
    Lower,
    Upper,
    Slugify,
    StripPrefix {
        prefix: String,
    },
    RegexReplace {
        pattern: String,
        replacement: String,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransformStep {
    #[serde(default)]
    pub target: TransformTarget,
    #[serde(flatten)]
    pub transform: TextTransform,
}
impl TransformStep {
    pub const fn new(target: TransformTarget, transform: TextTransform) -> Self {
        Self { target, transform }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RouteRule {
    pub extensions: Vec<String>,
    pub pattern: Option<String>,
    pub template: String,
    pub transforms: Vec<TransformStep>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PathTransformConfig {
    pub template: String,
    pub transforms: Vec<TransformStep>,
    pub routes: Vec<RouteRule>,
    pub ignore: Vec<String>,
    pub collision: CollisionPolicy,
    pub camera_fallback: String,
    pub date_fallback: NaiveDate,
    pub seq_start: u64,
}
impl Default for PathTransformConfig {
    fn default() -> Self {
        Self {
            template: DEFAULT_TEMPLATE.into(),
            transforms: Vec::new(),
            routes: Vec::new(),
            ignore: Vec::new(),
            collision: CollisionPolicy::default(),
            camera_fallback: "unknown-camera".into(),
            date_fallback: NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
            seq_start: 1,
        }
    }
}

#[derive(Debug, Clone)]
enum Part {
    Lit(String),
    Var(String),
}
type Step = (TransformStep, Option<Regex>);
type Route = (Vec<String>, Option<GlobMatcher>, Vec<Part>, Vec<Step>);

fn terr(e: impl std::fmt::Display) -> TransferError {
    TransferError::InvalidTemplate(e.to_string())
}

fn parse_template(raw: &str) -> Result<Vec<Part>> {
    let bad = |m: &str| terr(format!("{m}: '{raw}'"));
    let ends = raw.is_empty() || raw.starts_with('/') || raw.ends_with('/');
    let chars = raw.contains('\\') || raw.chars().any(char::is_control) || has_drive_prefix(raw);
    if ends || chars || raw.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err(bad("unsafe or non-relative template"));
    }
    let (mut parts, mut rest) = (Vec::new(), raw);
    while let Some(open) = rest.find('{') {
        if rest[..open].contains('}') {
            return Err(bad("unmatched '}'"));
        }
        if open > 0 {
            parts.push(Part::Lit(rest[..open].into()));
        }
        let close = rest[open + 1..].find('}').ok_or_else(|| bad("unclosed"))?;
        let name = &rest[open + 1..open + 1 + close];
        let w = name.strip_prefix("seq:0").and_then(|s| s.parse().ok());
        let known = EXIF_VARS.contains(&name) || OTHER_VARS.contains(&name);
        if !known && !w.is_some_and(|n: usize| (1..=16).contains(&n)) {
            return Err(bad("unknown placeholder"));
        }
        parts.push(Part::Var(name.into()));
        rest = &rest[open + 2 + close..];
    }
    if rest.contains('}') {
        return Err(bad("unmatched '}'"));
    }
    if !rest.is_empty() {
        parts.push(Part::Lit(rest.into()));
    }
    Ok(parts)
}

fn has_var(parts: &[Part], names: &[&str]) -> bool {
    let hit = |p: &Part| matches!(p, Part::Var(v) if names.contains(&v.as_str()));
    parts.iter().any(hit)
}

fn compile_steps(steps: &[TransformStep]) -> Result<Vec<Step>> {
    let mut out = Vec::with_capacity(steps.len());
    for s in steps {
        let re = match &s.transform {
            TextTransform::RegexReplace { pattern, .. } => Some(Regex::new(pattern).map_err(terr)?),
            _ => None,
        };
        out.push((s.clone(), re));
    }
    Ok(out)
}

fn apply_steps(mut val: String, target: TransformTarget, steps: &[Step]) -> String {
    let multi = matches!(target, TransformTarget::SrcDir | TransformTarget::Path);
    for (step, re) in steps.iter().filter(|(s, _)| s.target == target) {
        val = match (&step.transform, re) {
            (TextTransform::Lower, _) => val.to_lowercase(),
            (TextTransform::Upper, _) => val.to_uppercase(),
            (TextTransform::Slugify, _) if multi => {
                let segs: Vec<_> = val.split('/').map(slugify).collect();
                segs.join("/")
            }
            (TextTransform::Slugify, _) => slugify(&val),
            (TextTransform::StripPrefix { prefix }, _) => {
                let s = val.strip_prefix(prefix.as_str()).unwrap_or(&val);
                if multi { s.trim_start_matches('/') } else { s }.into()
            }
            (TextTransform::RegexReplace { replacement, .. }, Some(r)) => {
                r.replace_all(&val, replacement.as_str()).into_owned()
            }
            (TextTransform::RegexReplace { .. }, None) => val,
        };
    }
    val
}

pub fn slugify(input: &str) -> String {
    let low = input.to_lowercase();
    let it = low.split(|c: char| !c.is_ascii_alphanumeric());
    it.filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath {
    pub path: RelPath,
    pub hash_pending: bool,
    pub matched_route: Option<usize>,
}
#[derive(Debug, Clone)]
pub struct PathTransform {
    config: PathTransformConfig,
    default_tpl: Vec<Part>,
    steps: Vec<Step>,
    routes: Vec<Route>,
    ignore: GlobSet,
}
impl PathTransform {
    pub fn compile(config: PathTransformConfig) -> Result<Self> {
        validate_single_segment(&config.camera_fallback)?;
        let default_tpl = parse_template(&config.template)?;
        let steps = compile_steps(&config.transforms)?;
        let mut ig = GlobSetBuilder::new();
        for pat in &config.ignore {
            ig.add(Glob::new(pat).map_err(terr)?);
        }
        let mut routes = Vec::with_capacity(config.routes.len());
        for r in &config.routes {
            let norm = |e: &String| e.trim_start_matches('.').to_ascii_lowercase();
            let exts = r.extensions.iter().map(norm).collect();
            let g = r.pattern.as_deref().map(Glob::new).transpose();
            let pat = g.map_err(terr)?.map(|g| g.compile_matcher());
            let mut rs = steps.clone();
            rs.extend(compile_steps(&r.transforms)?);
            routes.push((exts, pat, parse_template(&r.template)?, rs));
        }
        let ignore = ig.build().map_err(terr)?;
        Ok(Self {
            config,
            default_tpl,
            steps,
            routes,
            ignore,
        })
    }
    pub fn from_template(template: impl Into<String>) -> Result<Self> {
        Self::compile(PathTransformConfig {
            template: template.into(),
            ..Default::default()
        })
    }
    pub const fn config(&self) -> &PathTransformConfig {
        &self.config
    }
    pub fn needs_header_probe(&self) -> bool {
        has_var(&self.default_tpl, EXIF_VARS)
            || self.routes.iter().any(|r| has_var(&r.2, EXIF_VARS))
    }
    pub fn needs_header_probe_for(&self, key: &RelPath) -> bool {
        has_var(self.select(key).1, EXIF_VARS)
    }
    pub fn is_ignored(&self, key: &RelPath) -> bool {
        self.ignore.is_match(key.as_str()) || self.ignore.is_match(key.file_name())
    }
    fn select(&self, key: &RelPath) -> (Option<usize>, &[Part], &[Step]) {
        let ext = key.stem_and_ext().1.to_ascii_lowercase();
        let hit = |g: &GlobMatcher| g.is_match(key.as_str()) || g.is_match(key.file_name());
        for (i, (exts, pat, tpl, steps)) in self.routes.iter().enumerate() {
            let e_ok = exts.is_empty() || exts.iter().any(|e| e == &ext);
            if (!exts.is_empty() || pat.is_some()) && e_ok && pat.as_ref().is_none_or(hit) {
                return (Some(i), tpl, steps);
            }
        }
        (None, &self.default_tpl, &self.steps)
    }
    /// Resolve `entry` into a jailed destination path, or `Ok(None)` when ignored.
    pub fn resolve(
        &self,
        entry: &EntryMeta,
        cap: Option<&CaptureMeta>,
        seq: u64,
        blake3: Option<AssetId>,
    ) -> Result<Option<ResolvedPath>> {
        let key = RelPath::parse(&entry.key)?;
        if self.is_ignored(&key) {
            return Ok(None);
        }
        let (matched_route, tpl, steps) = self.select(&key);
        let (raw_stem, ext) = key.stem_and_ext();
        let stem = apply_steps(raw_stem.into(), TransformTarget::Stem, steps);
        validate_single_segment(&stem)?;
        let src_dir = apply_steps(key.parent_dir().into(), TransformTarget::SrcDir, steps);
        if !src_dir.is_empty() {
            RelPath::parse(&src_dir)?;
        }
        let mut cam = String::new();
        if has_var(tpl, &["camera"]) {
            let lbl = cap.and_then(CaptureMeta::camera_label);
            let raw = lbl.unwrap_or(&self.config.camera_fallback);
            validate_single_segment(raw)?;
            cam = apply_steps(raw.into(), TransformTarget::Camera, steps);
            validate_single_segment(&cam)?;
        }
        let cdate = cap.and_then(CaptureMeta::resolved_date);
        let mdate = entry.mtime_ns.map(date_from_unix_ns);
        let date = cdate.or(mdate).unwrap_or(self.config.date_fallback);
        let digest = blake3.or(entry.blake3);
        let hash_pending = has_var(tpl, &["blake3_8"]) && digest.is_none();
        let h8 = digest.map_or_else(|| PENDING_BLAKE3_8.into(), AssetId::short_hex_8);
        let (mut out, mut skip_slash) = (String::new(), false);
        for part in tpl {
            let drop_s = std::mem::take(&mut skip_slash);
            let Part::Var(v) = part else {
                let Part::Lit(s) = part else { unreachable!() };
                let s = if drop_s {
                    s.strip_prefix('/').unwrap_or(s)
                } else {
                    s
                };
                out.push_str(s);
                continue;
            };
            match v.as_str() {
                "yyyy" => out.push_str(&format!("{:04}", date.year())),
                "mm" => out.push_str(&format!("{:02}", date.month())),
                "dd" => out.push_str(&format!("{:02}", date.day())),
                "camera" => out.push_str(&cam),
                "src_dir" if src_dir.is_empty() => {
                    skip_slash = out.is_empty() || out.ends_with('/');
                }
                "src_dir" => out.push_str(&src_dir),
                "stem" => out.push_str(&stem),
                "ext" | "ext_lower" if ext.is_empty() => {
                    if out.ends_with('.') {
                        out.pop();
                    }
                }
                "ext" => out.push_str(ext),
                "ext_lower" => out.push_str(&ext.to_ascii_lowercase()),
                "blake3_8" => out.push_str(&h8),
                "seq" => out.push_str(&seq.to_string()),
                s => {
                    let w: usize = s[5..].parse().unwrap_or(0);
                    out.push_str(&format!("{seq:0w$}"));
                }
            }
        }
        let path = RelPath::parse(&apply_steps(out, TransformTarget::Path, steps))?;
        Ok(Some(ResolvedPath {
            path,
            hash_pending,
            matched_route,
        }))
    }
    pub fn plan_batch(
        &self,
        source: EndpointUri,
        dests: &[EndpointUri],
        mode: TransferMode,
        entries: &[(EntryMeta, Option<CaptureMeta>)],
    ) -> Result<TransferPlan> {
        let mut ordered: Vec<_> = entries.iter().collect();
        ordered.sort_by(|a, b| a.0.key.cmp(&b.0.key));
        let (mut taken, mut items, mut skipped) = (BTreeSet::new(), Vec::new(), Vec::new());
        let (mut total_known_bytes, mut seq) = (0u64, self.config.seq_start);
        for (entry, cap) in ordered {
            let Some(res) = self.resolve(entry, cap.as_ref(), seq, entry.blake3)? else {
                let (key, reason) = (entry.key.clone(), SkipReason::IgnoredByGlob);
                skipped.push(PlannedSkip { key, reason });
                continue;
            };
            let dk = match (taken.contains(&res.path), self.config.collision) {
                (true, CollisionPolicy::AutoSuffix) => {
                    next_suffix(&res.path, |p| taken.contains(p))?
                }
                (true, CollisionPolicy::Fail) => {
                    return Err(TransferError::Collision(res.path.to_string()));
                }
                _ => res.path.clone(),
            };
            taken.insert(dk.clone());
            let mk = |ep: &EndpointUri| PlannedDest {
                endpoint: ep.clone(),
                dest_key: dk.clone(),
                hash_pending: res.hash_pending,
            };
            total_known_bytes = total_known_bytes.saturating_add(entry.size_bytes.unwrap_or(0));
            items.push(PlannedTransfer {
                source_entry: entry.clone(),
                sequence: seq,
                destinations: dests.iter().map(mk).collect(),
            });
            seq = seq.saturating_add(1);
        }
        Ok(TransferPlan {
            source,
            mode,
            items,
            skipped,
            total_known_bytes,
        })
    }
}

pub fn next_suffix(base: &RelPath, mut exists: impl FnMut(&RelPath) -> bool) -> Result<RelPath> {
    for n in 1..=MAX_COLLISION_SUFFIX {
        let cand = base.with_numeric_suffix(n)?;
        if !exists(&cand) {
            return Ok(cand);
        }
    }
    Err(TransferError::Collision(base.to_string()))
}
