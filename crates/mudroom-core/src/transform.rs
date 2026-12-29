use std::collections::{BTreeMap, BTreeSet};

use globset::{Glob, GlobMatcher, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::domain::{
    AssetId, CaptureDate, CaptureMeta, CollisionPolicy, EndpointUri, EntryMeta, PlannedDest,
    PlannedSkip, PlannedTransfer, RelPath, SkipReason, TransferError, TransferMode, TransferPlan,
    has_drive_prefix, validate_single_segment,
};

/// Default path template preserving relative source hierarchy and filename.
pub const DEFAULT_TEMPLATE: &str = "{src_dir}/{stem}.{ext}";
/// Placeholder emitted for `{blake3_8}` during dry-run planning when the digest is unknown.
pub const PENDING_BLAKE3_8: &str = "00000000";
/// Maximum numeric suffix attempts before failing deterministic collision resolution.
pub const MAX_COLLISION_SUFFIX: u32 = 100_000;
/// Maximum zero-padding width accepted for `{seq:0N}`.
const MAX_SEQ_WIDTH: usize = 16;

/// Which field a [`TransformStep`] modifies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransformTarget {
    /// File stem (`{stem}`).
    #[default]
    Stem,
    /// Camera label (`{camera}`).
    Camera,
    /// Source parent directory (`{src_dir}`).
    SrcDir,
    /// Full rendered relative path (re-validated by [`RelPath::parse`] afterwards).
    Path,
}

/// Pure text transformation applied inside [`PathTransform`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TextTransform {
    /// Lowercase text (Unicode-aware).
    Lower,
    /// Uppercase text (Unicode-aware).
    Upper,
    /// ASCII-friendly hyphenated slug (applied per segment when targeting `src_dir`/`path`).
    Slugify,
    /// Strip a literal leading prefix if present.
    StripPrefix { prefix: String },
    /// Replace all matches of a regular expression.
    RegexReplace {
        pattern: String,
        replacement: String,
    },
}

/// A targeted [`TextTransform`] step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransformStep {
    #[serde(default)]
    pub target: TransformTarget,
    #[serde(flatten)]
    pub transform: TextTransform,
}

impl TransformStep {
    /// Convenience constructor.
    pub const fn new(target: TransformTarget, transform: TextTransform) -> Self {
        Self { target, transform }
    }
}

/// Pattern/extension routing rule overriding the default template (first match wins).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteRule {
    /// Case-insensitive file extensions (with or without leading `.`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    /// Optional glob matched against the full relative source key or file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Destination path template for matching entries.
    pub template: String,
    /// Optional extra transforms applied after global transforms for this route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transforms: Vec<TransformStep>,
}

fn default_template() -> String {
    DEFAULT_TEMPLATE.to_owned()
}

fn default_camera_fallback() -> String {
    "unknown-camera".to_owned()
}

fn default_date_fallback() -> CaptureDate {
    CaptureDate::EPOCH
}

fn default_seq_start() -> u64 {
    1
}

/// Serializable configuration for [`PathTransform`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathTransformConfig {
    /// Default template when no [`RouteRule`] matches.
    #[serde(default = "default_template")]
    pub template: String,
    /// Ordered routing rules (first match wins).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteRule>,
    /// Glob patterns for entries to ignore (matched against relative key and basename).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    /// Global text transforms applied in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transforms: Vec<TransformStep>,
    /// Collision policy for duplicate destination keys.
    #[serde(default)]
    pub collision: CollisionPolicy,
    /// Fallback `{camera}` value when no EXIF camera label is present.
    #[serde(default = "default_camera_fallback")]
    pub camera_fallback: String,
    /// Fallback date when neither EXIF capture date nor `mtime_ns` is present.
    #[serde(default = "default_date_fallback")]
    pub date_fallback: CaptureDate,
    /// Starting sequence number for `{seq}` / `{seq:04}` during batch planning.
    #[serde(default = "default_seq_start")]
    pub seq_start: u64,
}

impl Default for PathTransformConfig {
    fn default() -> Self {
        Self {
            template: default_template(),
            routes: Vec::new(),
            ignore: Vec::new(),
            transforms: Vec::new(),
            collision: CollisionPolicy::default(),
            camera_fallback: default_camera_fallback(),
            date_fallback: default_date_fallback(),
            seq_start: default_seq_start(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateToken {
    Literal(String),
    SrcDir,
    Stem,
    Ext,
    ExtLower,
    Year,
    Month,
    Day,
    Camera,
    Seq { width: usize },
    Blake3Short,
}

#[derive(Debug, Clone)]
struct CompiledTemplate {
    tokens: Vec<TemplateToken>,
    uses_blake3: bool,
    uses_camera: bool,
}

impl CompiledTemplate {
    fn parse(raw: &str) -> Result<Self, TransferError> {
        if raw.is_empty() {
            return Err(TransferError::InvalidTemplate(
                "template must not be empty".to_owned(),
            ));
        }
        if raw.contains('\0') {
            return Err(TransferError::PathTraversal {
                input: raw.replace('\0', "\\0"),
                reason: "template contains NUL byte".to_owned(),
            });
        }
        if raw.starts_with('/') || raw.starts_with('\\') || raw.contains('\\') {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "template must be a relative POSIX path without backslashes".to_owned(),
            });
        }
        if has_drive_prefix(raw) {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "template contains Windows drive prefix".to_owned(),
            });
        }
        if raw.split('/').any(|seg| seg == "..") {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "template contains '..' segment".to_owned(),
            });
        }

        let mut tokens = Vec::new();
        let mut uses_blake3 = false;
        let mut uses_camera = false;
        let mut rest = raw;

        while !rest.is_empty() {
            if let Some(open) = rest.find('{') {
                if open > 0 {
                    let lit = &rest[..open];
                    if lit.contains('}') {
                        return Err(TransferError::InvalidTemplate(format!(
                            "unmatched '}}' in template '{raw}'"
                        )));
                    }
                    tokens.push(TemplateToken::Literal(lit.to_owned()));
                }
                let after_open = &rest[open + 1..];
                let Some(close) = after_open.find('}') else {
                    return Err(TransferError::InvalidTemplate(format!(
                        "unclosed '{{' in template '{raw}'"
                    )));
                };
                let name = &after_open[..close];
                let tok = parse_token(name, raw)?;
                if matches!(tok, TemplateToken::Blake3Short) {
                    uses_blake3 = true;
                }
                if matches!(tok, TemplateToken::Camera) {
                    uses_camera = true;
                }
                tokens.push(tok);
                rest = &after_open[close + 1..];
            } else {
                if rest.contains('}') {
                    return Err(TransferError::InvalidTemplate(format!(
                        "unmatched '}}' in template '{raw}'"
                    )));
                }
                tokens.push(TemplateToken::Literal(rest.to_owned()));
                break;
            }
        }

        Ok(Self {
            tokens,
            uses_blake3,
            uses_camera,
        })
    }
}

fn parse_token(name: &str, raw: &str) -> Result<TemplateToken, TransferError> {
    match name {
        "src_dir" => Ok(TemplateToken::SrcDir),
        "stem" => Ok(TemplateToken::Stem),
        "ext" => Ok(TemplateToken::Ext),
        "ext_lower" => Ok(TemplateToken::ExtLower),
        "yyyy" => Ok(TemplateToken::Year),
        "mm" => Ok(TemplateToken::Month),
        "dd" => Ok(TemplateToken::Day),
        "camera" => Ok(TemplateToken::Camera),
        "blake3_8" => Ok(TemplateToken::Blake3Short),
        "seq" => Ok(TemplateToken::Seq { width: 1 }),
        other if other.starts_with("seq:") => {
            let spec = &other[4..];
            if spec.is_empty() || !spec.bytes().all(|b| b.is_ascii_digit()) {
                return Err(TransferError::InvalidTemplate(format!(
                    "invalid sequence format '{{{other}}}' in '{raw}'"
                )));
            }
            let width = spec.parse::<usize>().map_err(|_| {
                TransferError::InvalidTemplate(format!(
                    "invalid sequence width '{{{other}}}' in '{raw}'"
                ))
            })?;
            if width == 0 || width > MAX_SEQ_WIDTH {
                return Err(TransferError::InvalidTemplate(format!(
                    "sequence width must be in 1..={MAX_SEQ_WIDTH}, got {width} in '{raw}'"
                )));
            }
            Ok(TemplateToken::Seq { width })
        }
        other => Err(TransferError::InvalidTemplate(format!(
            "unknown template placeholder '{{{other}}}' in '{raw}'"
        ))),
    }
}

#[derive(Debug, Clone)]
enum CompiledOp {
    Lower,
    Upper,
    Slugify,
    StripPrefix(String),
    RegexReplace { regex: Regex, replacement: String },
}

#[derive(Debug, Clone)]
struct CompiledStep {
    target: TransformTarget,
    op: CompiledOp,
}

impl CompiledStep {
    fn compile(step: &TransformStep) -> Result<Self, TransferError> {
        let op = match &step.transform {
            TextTransform::Lower => CompiledOp::Lower,
            TextTransform::Upper => CompiledOp::Upper,
            TextTransform::Slugify => CompiledOp::Slugify,
            TextTransform::StripPrefix { prefix } => CompiledOp::StripPrefix(prefix.clone()),
            TextTransform::RegexReplace {
                pattern,
                replacement,
            } => {
                if replacement.contains('\0') {
                    return Err(TransferError::PathTraversal {
                        input: replacement.replace('\0', "\\0"),
                        reason: "regex replacement contains NUL byte".to_owned(),
                    });
                }
                let regex = Regex::new(pattern).map_err(|e| {
                    TransferError::InvalidConfig(format!("invalid regex '{pattern}': {e}"))
                })?;
                CompiledOp::RegexReplace {
                    regex,
                    replacement: replacement.clone(),
                }
            }
        };
        Ok(Self {
            target: step.target,
            op,
        })
    }

    fn apply(&self, value: &str, multi_segment: bool) -> String {
        match &self.op {
            CompiledOp::Lower => value.to_lowercase(),
            CompiledOp::Upper => value.to_uppercase(),
            CompiledOp::Slugify => {
                if multi_segment {
                    value.split('/').map(slugify).collect::<Vec<_>>().join("/")
                } else {
                    slugify(value)
                }
            }
            CompiledOp::StripPrefix(prefix) => {
                let stripped = value.strip_prefix(prefix.as_str()).unwrap_or(value);
                if multi_segment && !prefix.is_empty() && stripped.len() < value.len() {
                    stripped.strip_prefix('/').unwrap_or(stripped).to_owned()
                } else {
                    stripped.to_owned()
                }
            }
            CompiledOp::RegexReplace { regex, replacement } => {
                regex.replace_all(value, replacement.as_str()).into_owned()
            }
        }
    }
}

#[derive(Debug, Clone)]
struct CompiledRoute {
    extensions: BTreeSet<String>,
    pattern: Option<GlobMatcher>,
    template: CompiledTemplate,
    transforms: Vec<CompiledStep>,
}

impl CompiledRoute {
    fn matches(&self, key: &RelPath, ext_lower: &str) -> bool {
        if !self.extensions.is_empty() && !self.extensions.contains(ext_lower) {
            return false;
        }
        if let Some(pat) = &self.pattern
            && !pat.is_match(key.as_str())
            && !pat.is_match(key.file_name())
        {
            return false;
        }
        true
    }
}

/// Convert a string into a deterministic lowercase ASCII-alphanumeric hyphenated slug.
pub fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Per-entry inputs passed to [`PathTransform::resolve`].
#[derive(Debug, Clone, Default)]
pub struct TransformContext<'a> {
    /// Optional capture metadata (e.g. EXIF from a `HeaderRing` probe).
    pub capture: Option<&'a CaptureMeta>,
    /// Sequence index for `{seq}` / `{seq:04}` (defaults to `1` when `0` is not requested).
    pub sequence: u64,
    /// Optional verified `blake3` digest overriding `entry.blake3`.
    pub blake3: Option<AssetId>,
}

/// Successfully resolved, traversal-jailed destination path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPath {
    pub path: RelPath,
    /// `true` when `{blake3_8}` was rendered with [`PENDING_BLAKE3_8`] because no
    /// digest was available yet.
    pub hash_pending: bool,
    /// Index of the matching [`RouteRule`], if any.
    pub matched_route: Option<usize>,
}

/// Result of evaluating [`PathTransform::resolve`] on a single entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransformOutcome {
    /// Entry matched an ignore glob and should not be transferred.
    Ignored,
    /// Entry resolved to a jailed relative destination path.
    Mapped(ResolvedPath),
}

/// Compiled, pure, zero-I/O deterministic path transformation engine.
#[derive(Debug, Clone)]
pub struct PathTransform {
    config: PathTransformConfig,
    default_template: CompiledTemplate,
    routes: Vec<CompiledRoute>,
    ignore: GlobSet,
    transforms: Vec<CompiledStep>,
}

impl PathTransform {
    /// Compile and validate a [`PathTransformConfig`].
    pub fn compile(config: PathTransformConfig) -> Result<Self, TransferError> {
        validate_single_segment(&config.camera_fallback, &config.camera_fallback)?;
        if CaptureDate::new(
            config.date_fallback.year,
            config.date_fallback.month,
            config.date_fallback.day,
        )
        .is_none()
        {
            return Err(TransferError::InvalidConfig(format!(
                "invalid date_fallback: {:?}",
                config.date_fallback
            )));
        }

        let default_template = CompiledTemplate::parse(&config.template)?;
        let transforms = config
            .transforms
            .iter()
            .map(CompiledStep::compile)
            .collect::<Result<Vec<_>, _>>()?;

        let mut routes = Vec::with_capacity(config.routes.len());
        for (idx, rule) in config.routes.iter().enumerate() {
            if rule.extensions.is_empty() && rule.pattern.is_none() {
                return Err(TransferError::InvalidConfig(format!(
                    "route rule #{idx} must specify at least one extension or a pattern"
                )));
            }
            let extensions = rule
                .extensions
                .iter()
                .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect();
            let pattern = match &rule.pattern {
                Some(p) => Some(
                    Glob::new(p)
                        .map_err(|e| {
                            TransferError::InvalidConfig(format!(
                                "invalid route glob '{p}' in rule #{idx}: {e}"
                            ))
                        })?
                        .compile_matcher(),
                ),
                None => None,
            };
            let template = CompiledTemplate::parse(&rule.template)?;
            let route_transforms = rule
                .transforms
                .iter()
                .map(CompiledStep::compile)
                .collect::<Result<Vec<_>, _>>()?;
            routes.push(CompiledRoute {
                extensions,
                pattern,
                template,
                transforms: route_transforms,
            });
        }

        let mut ignore_builder = GlobSetBuilder::new();
        for pat in &config.ignore {
            let glob = Glob::new(pat).map_err(|e| {
                TransferError::InvalidConfig(format!("invalid ignore glob '{pat}': {e}"))
            })?;
            ignore_builder.add(glob);
        }
        let ignore = ignore_builder.build().map_err(|e| {
            TransferError::InvalidConfig(format!("failed to build ignore set: {e}"))
        })?;

        Ok(Self {
            config,
            default_template,
            routes,
            ignore,
            transforms,
        })
    }

    /// Compile a simple single-template [`PathTransform`] with default settings.
    pub fn from_template(template: impl Into<String>) -> Result<Self, TransferError> {
        Self::compile(PathTransformConfig {
            template: template.into(),
            ..PathTransformConfig::default()
        })
    }

    /// Borrow the source configuration.
    #[inline]
    pub const fn config(&self) -> &PathTransformConfig {
        &self.config
    }

    /// Configured collision policy.
    #[inline]
    pub const fn collision_policy(&self) -> CollisionPolicy {
        self.config.collision
    }

    /// Returns `true` if the default template or any route uses `{blake3_8}`.
    pub fn uses_blake3(&self) -> bool {
        self.default_template.uses_blake3 || self.routes.iter().any(|r| r.template.uses_blake3)
    }

    /// Check whether a validated source key matches an ignore glob.
    pub fn is_ignored(&self, key: &RelPath) -> bool {
        self.ignore.is_match(key.as_str()) || self.ignore.is_match(key.file_name())
    }

    /// Resolve a single entry's destination [`RelPath`], failing closed on any
    /// traversal, NUL byte, absolute path, backslash, UNC, or drive-prefix escape
    /// in either the source key, EXIF camera metadata, or post-transform output.
    pub fn resolve(
        &self,
        entry: &EntryMeta,
        ctx: &TransformContext<'_>,
    ) -> Result<TransformOutcome, TransferError> {
        // Always enforce the traversal jail on the source key before ignore/routing.
        let src_key = RelPath::parse(&entry.key)?;
        if self.is_ignored(&src_key) {
            return Ok(TransformOutcome::Ignored);
        }

        let (raw_stem, raw_ext) = src_key.stem_and_ext();
        let ext_lower = raw_ext.to_ascii_lowercase();

        let matched = self
            .routes
            .iter()
            .enumerate()
            .find(|(_, r)| r.matches(&src_key, &ext_lower));
        let (matched_route, template, route_steps) = match matched {
            Some((idx, r)) => (Some(idx), &r.template, r.transforms.as_slice()),
            None => (None, &self.default_template, &[][..]),
        };

        // Fail-closed validation of untrusted EXIF camera metadata before any
        // slugify/regex transform can mask traversal or NUL injection.
        let raw_camera = if let Some(cam) = ctx.capture.and_then(CaptureMeta::camera_label) {
            let trimmed = cam.trim();
            if template.uses_camera {
                validate_single_segment(trimmed, cam)?;
            }
            trimmed
        } else {
            self.config.camera_fallback.as_str()
        };

        let mut src_dir = src_key.parent_dir().to_owned();
        let mut stem = raw_stem.to_owned();
        let mut camera = raw_camera.to_owned();

        for step in self.transforms.iter().chain(route_steps.iter()) {
            match step.target {
                TransformTarget::Stem => stem = step.apply(&stem, false),
                TransformTarget::Camera => camera = step.apply(&camera, false),
                TransformTarget::SrcDir => src_dir = step.apply(&src_dir, true),
                TransformTarget::Path => {}
            }
        }

        // Re-validate transformed components before template interpolation so a
        // regex replacement cannot inject path separators or `..` into a segment.
        if !src_dir.is_empty() {
            let _ = RelPath::parse(&src_dir)?;
        }
        if template.uses_camera {
            validate_single_segment(&camera, &camera)?;
        }
        if template.tokens.contains(&TemplateToken::Stem) {
            validate_single_segment(&stem, &stem)?;
        }

        let date = ctx
            .capture
            .and_then(|c| c.resolve_date(entry.mtime_ns))
            .or_else(|| entry.mtime_ns.and_then(CaptureDate::from_unix_ns))
            .unwrap_or(self.config.date_fallback);

        let digest = ctx.blake3.or(entry.blake3);
        let hash_pending = template.uses_blake3 && digest.is_none();
        let blake3_8 = digest
            .map(|d| d.short_hex_8())
            .unwrap_or_else(|| PENDING_BLAKE3_8.to_owned());

        let mut rendered = String::new();
        let mut skip_next_leading_slash = false;
        for tok in &template.tokens {
            match tok {
                TemplateToken::Literal(lit) => {
                    let piece = if skip_next_leading_slash {
                        skip_next_leading_slash = false;
                        lit.strip_prefix('/').unwrap_or(lit)
                    } else {
                        lit.as_str()
                    };
                    rendered.push_str(piece);
                }
                TemplateToken::SrcDir => {
                    skip_next_leading_slash = false;
                    if src_dir.is_empty() {
                        if rendered.is_empty() || rendered.ends_with('/') {
                            skip_next_leading_slash = true;
                        }
                    } else {
                        rendered.push_str(&src_dir);
                    }
                }
                TemplateToken::Stem => {
                    skip_next_leading_slash = false;
                    rendered.push_str(&stem);
                }
                TemplateToken::Ext => {
                    skip_next_leading_slash = false;
                    push_extension(&mut rendered, raw_ext);
                }
                TemplateToken::ExtLower => {
                    skip_next_leading_slash = false;
                    push_extension(&mut rendered, &ext_lower);
                }
                TemplateToken::Year => {
                    skip_next_leading_slash = false;
                    rendered.push_str(&format!("{:04}", date.year));
                }
                TemplateToken::Month => {
                    skip_next_leading_slash = false;
                    rendered.push_str(&format!("{:02}", date.month));
                }
                TemplateToken::Day => {
                    skip_next_leading_slash = false;
                    rendered.push_str(&format!("{:02}", date.day));
                }
                TemplateToken::Camera => {
                    skip_next_leading_slash = false;
                    rendered.push_str(&camera);
                }
                TemplateToken::Seq { width } => {
                    skip_next_leading_slash = false;
                    rendered.push_str(&format!("{:0width$}", ctx.sequence, width = *width));
                }
                TemplateToken::Blake3Short => {
                    skip_next_leading_slash = false;
                    rendered.push_str(&blake3_8);
                }
            }
        }

        for step in self.transforms.iter().chain(route_steps.iter()) {
            if step.target == TransformTarget::Path {
                rendered = step.apply(&rendered, true);
            }
        }

        let path = RelPath::parse(&rendered)?;
        Ok(TransformOutcome::Mapped(ResolvedPath {
            path,
            hash_pending,
            matched_route,
        }))
    }

    /// Build a deterministic [`TransferPlan`] from entries and optional capture
    /// metadata, sorting by source key and resolving intra-batch collisions
    /// according to [`Self::collision_policy`].
    pub fn plan_batch(
        &self,
        source: EndpointUri,
        destinations: &[EndpointUri],
        mode: TransferMode,
        entries: &[(EntryMeta, Option<CaptureMeta>)],
        existing_per_dest: &BTreeMap<EndpointUri, BTreeSet<RelPath>>,
    ) -> Result<TransferPlan, TransferError> {
        let mut ordered: Vec<&(EntryMeta, Option<CaptureMeta>)> = entries.iter().collect();
        ordered.sort_by(|a, b| a.0.key.cmp(&b.0.key));

        let mut taken: BTreeMap<EndpointUri, BTreeSet<RelPath>> = existing_per_dest.clone();
        let mut items = Vec::new();
        let mut skipped = Vec::new();
        let mut total_known_bytes = 0u64;
        let mut seq = self.config.seq_start;

        for (entry, capture) in ordered {
            let ctx = TransformContext {
                capture: capture.as_ref(),
                sequence: seq,
                blake3: entry.blake3,
            };
            match self.resolve(entry, &ctx)? {
                TransformOutcome::Ignored => {
                    skipped.push(PlannedSkip {
                        key: entry.key.clone(),
                        reason: SkipReason::IgnoredByGlob,
                    });
                }
                TransformOutcome::Mapped(resolved) => {
                    let mut planned_dests = Vec::with_capacity(destinations.len());
                    for dest in destinations {
                        let dest_taken = taken.entry(dest.clone()).or_default();
                        let final_key = if dest_taken.contains(&resolved.path) {
                            match self.config.collision {
                                CollisionPolicy::AutoSuffix => {
                                    next_collision_path(&resolved.path, |p| dest_taken.contains(p))?
                                }
                                CollisionPolicy::Fail => {
                                    return Err(TransferError::Collision {
                                        dest_key: resolved.path.to_string(),
                                        policy: CollisionPolicy::Fail,
                                    });
                                }
                                CollisionPolicy::Overwrite | CollisionPolicy::SkipIfSameHash => {
                                    resolved.path.clone()
                                }
                            }
                        } else {
                            resolved.path.clone()
                        };
                        dest_taken.insert(final_key.clone());
                        planned_dests.push(PlannedDest {
                            endpoint: dest.clone(),
                            dest_key: final_key,
                            already_committed: false,
                        });
                    }
                    if let Some(sz) = entry.size_bytes {
                        total_known_bytes = total_known_bytes.saturating_add(sz);
                    }
                    items.push(PlannedTransfer {
                        source_entry: entry.clone(),
                        sequence: seq,
                        destinations: planned_dests,
                        hash_pending: resolved.hash_pending,
                        matched_route: resolved.matched_route,
                    });
                    seq = seq.saturating_add(1);
                }
            }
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

fn push_extension(out: &mut String, ext: &str) {
    if ext.is_empty() {
        if out.ends_with('.') {
            out.pop();
        }
    } else {
        out.push_str(ext);
    }
}

/// Decision returned by [`resolve_collision`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollisionResolution {
    /// Write/commit to the given destination key (replacing only when `overwrite` is true).
    Write { key: RelPath, overwrite: bool },
    /// Existing destination already matches the incoming `blake3` digest.
    SkipSameHash { key: RelPath },
}

/// Compute the first unused deterministic suffixed path (`stem_1.ext`, `stem_2.ext`, ...).
pub fn next_collision_path<F>(
    candidate: &RelPath,
    mut is_taken: F,
) -> Result<RelPath, TransferError>
where
    F: FnMut(&RelPath) -> bool,
{
    for n in 1..=MAX_COLLISION_SUFFIX {
        let next = candidate.with_numeric_suffix(n)?;
        if !is_taken(&next) {
            return Ok(next);
        }
    }
    Err(TransferError::Collision {
        dest_key: candidate.to_string(),
        policy: CollisionPolicy::AutoSuffix,
    })
}

/// Pure collision-policy decision given whether `candidate` exists and optional digests.
pub fn resolve_collision<F>(
    candidate: &RelPath,
    policy: CollisionPolicy,
    existing_hash: Option<AssetId>,
    incoming_hash: AssetId,
    mut is_taken: F,
) -> Result<CollisionResolution, TransferError>
where
    F: FnMut(&RelPath) -> bool,
{
    if !is_taken(candidate) {
        return Ok(CollisionResolution::Write {
            key: candidate.clone(),
            overwrite: false,
        });
    }
    match policy {
        CollisionPolicy::SkipIfSameHash => {
            if existing_hash == Some(incoming_hash) {
                Ok(CollisionResolution::SkipSameHash {
                    key: candidate.clone(),
                })
            } else {
                Err(TransferError::Collision {
                    dest_key: candidate.to_string(),
                    policy,
                })
            }
        }
        CollisionPolicy::AutoSuffix => {
            let key = next_collision_path(candidate, is_taken)?;
            Ok(CollisionResolution::Write {
                key,
                overwrite: false,
            })
        }
        CollisionPolicy::Overwrite => Ok(CollisionResolution::Write {
            key: candidate.clone(),
            overwrite: true,
        }),
        CollisionPolicy::Fail => Err(TransferError::Collision {
            dest_key: candidate.to_string(),
            policy,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_placeholders_and_transforms() {
        let cfg = PathTransformConfig {
            template: "{yyyy}/{mm}/{dd}/{camera}/{src_dir}/{stem}_{seq:04}_{blake3_8}.{ext_lower}"
                .to_owned(),
            transforms: vec![
                TransformStep::new(TransformTarget::Camera, TextTransform::Slugify),
                TransformStep::new(
                    TransformTarget::SrcDir,
                    TextTransform::StripPrefix {
                        prefix: "DCIM".to_owned(),
                    },
                ),
                TransformStep::new(TransformTarget::SrcDir, TextTransform::Lower),
                TransformStep::new(
                    TransformTarget::Stem,
                    TextTransform::RegexReplace {
                        pattern: "^IMG_".to_owned(),
                        replacement: "shot_".to_owned(),
                    },
                ),
                TransformStep::new(TransformTarget::Stem, TextTransform::Upper),
            ],
            ..PathTransformConfig::default()
        };
        let tx = PathTransform::compile(cfg).unwrap();
        let entry = EntryMeta {
            key: "DCIM/100RICOH/IMG_42.DNG".to_owned(),
            size_bytes: Some(1024),
            mtime_ns: None,
            etag: None,
            blake3: Some(AssetId::from_bytes([0xab; 32])),
        };
        let capture = CaptureMeta {
            camera_model: Some("RICOH GR IIIx".to_owned()),
            capture_time: Some("2026:12:29 09:15:00".to_owned()),
            ..CaptureMeta::default()
        };
        let out = tx
            .resolve(
                &entry,
                &TransformContext {
                    capture: Some(&capture),
                    sequence: 7,
                    blake3: None,
                },
            )
            .unwrap();
        match out {
            TransformOutcome::Mapped(r) => {
                assert_eq!(
                    r.path.as_str(),
                    "2026/12/29/ricoh-gr-iiix/100ricoh/SHOT_42_0007_abababab.dng"
                );
                assert!(!r.hash_pending);
            }
            TransformOutcome::Ignored => panic!("unexpected ignore"),
        }
    }

    #[test]
    fn root_file_and_extensionless_file_render_cleanly() {
        let tx = PathTransform::from_template(DEFAULT_TEMPLATE).unwrap();
        let out = tx
            .resolve(&EntryMeta::new("README"), &TransformContext::default())
            .unwrap();
        assert_eq!(
            out,
            TransformOutcome::Mapped(ResolvedPath {
                path: RelPath::parse("README").unwrap(),
                hash_pending: false,
                matched_route: None,
            })
        );
    }

    #[test]
    fn routing_and_ignore_globs() {
        let cfg = PathTransformConfig {
            template: "other/{stem}.{ext}".to_owned(),
            ignore: vec![
                "*.tmp".to_owned(),
                ".DS_Store".to_owned(),
                "THM/**".to_owned(),
            ],
            routes: vec![
                RouteRule {
                    extensions: vec!["dng".to_owned(), ".ARW".to_owned()],
                    pattern: None,
                    template: "raw/{stem}.{ext_lower}".to_owned(),
                    transforms: Vec::new(),
                },
                RouteRule {
                    extensions: Vec::new(),
                    pattern: Some("*.xmp".to_owned()),
                    template: "sidecars/{stem}.{ext_lower}".to_owned(),
                    transforms: Vec::new(),
                },
            ],
            ..PathTransformConfig::default()
        };
        let tx = PathTransform::compile(cfg).unwrap();
        assert_eq!(
            tx.resolve(&EntryMeta::new("a/.DS_Store"), &TransformContext::default())
                .unwrap(),
            TransformOutcome::Ignored
        );
        assert_eq!(
            tx.resolve(&EntryMeta::new("THM/x.jpg"), &TransformContext::default())
                .unwrap(),
            TransformOutcome::Ignored
        );
        let raw = tx
            .resolve(&EntryMeta::new("a/P1.DNG"), &TransformContext::default())
            .unwrap();
        assert!(
            matches!(raw, TransformOutcome::Mapped(r) if r.path.as_str() == "raw/P1.dng" && r.matched_route == Some(0))
        );
        let xmp = tx
            .resolve(&EntryMeta::new("a/P1.xmp"), &TransformContext::default())
            .unwrap();
        assert!(
            matches!(xmp, TransformOutcome::Mapped(r) if r.path.as_str() == "sidecars/P1.xmp" && r.matched_route == Some(1))
        );
    }

    #[test]
    fn traversal_jail_rejects_malicious_keys_camera_templates_and_regex() {
        let tx = PathTransform::compile(PathTransformConfig {
            template: "{camera}/{stem}.{ext}".to_owned(),
            transforms: vec![TransformStep::new(
                TransformTarget::Camera,
                TextTransform::Slugify,
            )],
            ..PathTransformConfig::default()
        })
        .unwrap();

        for bad_key in [
            "../../etc/passwd",
            "/abs/path",
            "img\0.jpg",
            "C:\\Windows\\win.ini",
            "//unc/share/a.jpg",
            "dir/../secret.jpg",
        ] {
            let err = tx
                .resolve(&EntryMeta::new(bad_key), &TransformContext::default())
                .unwrap_err();
            assert!(
                matches!(err, TransferError::PathTraversal { .. }),
                "key {bad_key:?} -> {err:?}"
            );
        }

        // Even with Slugify configured, malicious EXIF camera strings fail closed.
        for bad_cam in [
            "../../etc/passwd",
            "/abs/path",
            "Canon\0EOS",
            "..",
            "C:evil",
            "a\\b",
        ] {
            let cap = CaptureMeta {
                camera_model: Some(bad_cam.to_owned()),
                ..CaptureMeta::default()
            };
            let err = tx
                .resolve(
                    &EntryMeta::new("ok.jpg"),
                    &TransformContext {
                        capture: Some(&cap),
                        sequence: 1,
                        blake3: None,
                    },
                )
                .unwrap_err();
            assert!(
                matches!(err, TransferError::PathTraversal { .. }),
                "camera {bad_cam:?} -> {err:?}"
            );
        }

        for bad_tpl in [
            "../{stem}",
            "/abs/{stem}",
            "C:/{stem}",
            "{stem}\\{ext}",
            "{stem}\0",
        ] {
            assert!(PathTransform::from_template(bad_tpl).is_err());
        }

        // Regex injecting `..` into stem is also blocked.
        let evil_re = PathTransform::compile(PathTransformConfig {
            template: "out/{stem}.{ext}".to_owned(),
            transforms: vec![TransformStep::new(
                TransformTarget::Stem,
                TextTransform::RegexReplace {
                    pattern: ".*".to_owned(),
                    replacement: "../../etc/passwd".to_owned(),
                },
            )],
            ..PathTransformConfig::default()
        })
        .unwrap();
        assert!(matches!(
            evil_re
                .resolve(&EntryMeta::new("ok.jpg"), &TransformContext::default())
                .unwrap_err(),
            TransferError::PathTraversal { .. }
        ));
    }

    #[test]
    fn deterministic_plan_batch_and_auto_suffix() {
        let tx = PathTransform::compile(PathTransformConfig {
            template: "flat/{stem}.{ext_lower}".to_owned(),
            collision: CollisionPolicy::AutoSuffix,
            ..PathTransformConfig::default()
        })
        .unwrap();
        let src = EndpointUri::parse("file:///src").unwrap();
        let dst = EndpointUri::parse("file:///dst").unwrap();
        let entries = vec![
            (EntryMeta::new("b/IMG.JPG"), None),
            (EntryMeta::new("a/IMG.jpg"), None),
            (EntryMeta::new("c/IMG.JPG"), None),
        ];
        let plan = tx
            .plan_batch(src, &[dst], TransferMode::Copy, &entries, &BTreeMap::new())
            .unwrap();
        let keys: Vec<&str> = plan
            .items
            .iter()
            .map(|i| i.destinations[0].dest_key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec!["flat/IMG.jpg", "flat/IMG_1.jpg", "flat/IMG_2.jpg"]
        );
        assert_eq!(plan.items[0].source_entry.key, "a/IMG.jpg");
    }
}
