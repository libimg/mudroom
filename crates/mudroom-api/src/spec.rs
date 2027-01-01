use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use thiserror::Error;

/// Errors returned while parsing or validating `api/api-spec.toml`.
#[derive(Debug, Error)]
pub enum SpecError {
    /// Failed to read `api/api-spec.toml` from disk.
    #[error("failed to read spec file `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// Failed to parse TOML syntax.
    #[error("invalid TOML in `{path}`: {source}")]
    Toml {
        path: String,
        #[source]
        source: toml::de::Error,
    },
    /// Semantic validation failure in `api/api-spec.toml`.
    #[error("spec validation failed: {0}")]
    Validation(String),
}

/// Top-level `api/api-spec.toml` document.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiSpec {
    pub schema_version: u32,
    #[serde(default)]
    pub error_code: Vec<ErrorCodeSpec>,
    #[serde(default, rename = "type")]
    pub types: Vec<TypeSpec>,
    #[serde(default)]
    pub op: Vec<OpSpec>,
    #[serde(default)]
    pub excluded: Vec<ExcludedSpec>,
}

/// Canonical error code definition (`[[error_code]]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorCodeSpec {
    pub id: String,
    pub rust: String,
    pub js: String,
    pub description: String,
}

/// Canonical type definition (`[[type]]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeSpec {
    pub name: String,
    pub kind: TypeKind,
    #[serde(default)]
    pub inner: Option<String>,
    #[serde(default)]
    pub variants: Vec<String>,
    #[serde(default)]
    pub fields: Vec<FieldSpec>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Supported schema type kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeKind {
    Newtype,
    Enum,
    Struct,
}

/// Struct field or operation parameter definition.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub description: Option<String>,
}

/// Canonical host operation (`[[op]]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpSpec {
    pub id: String,
    pub module: String,
    pub stability: String,
    pub bindings: Vec<String>,
    pub rust: String,
    pub js: String,
    #[serde(default)]
    pub params: Vec<FieldSpec>,
    pub returns: String,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub conformance: Vec<String>,
}

/// Explicitly excluded item (`[[excluded]]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedSpec {
    pub rust: String,
    pub reason: String,
}

impl ApiSpec {
    /// Parses and validates `api/api-spec.toml` from a file path.
    pub fn from_file(path: &Path) -> Result<Self, SpecError> {
        let raw = std::fs::read_to_string(path).map_err(|source| SpecError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let spec: Self = toml::from_str(&raw).map_err(|source| SpecError::Toml {
            path: path.display().to_string(),
            source,
        })?;
        spec.validate()?;
        Ok(spec)
    }

    /// Parses and validates `api/api-spec.toml` from TOML text.
    pub fn parse_str(raw: &str) -> Result<Self, SpecError> {
        let spec: Self = toml::from_str(raw).map_err(|source| SpecError::Toml {
            path: "<memory>".to_string(),
            source,
        })?;
        spec.validate()?;
        Ok(spec)
    }

    /// Validates all cross-references and boundary invariants.
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.schema_version != 1 {
            return Err(SpecError::Validation(format!(
                "unsupported schema_version {} (expected 1)",
                self.schema_version
            )));
        }
        if self.error_code.is_empty() {
            return Err(SpecError::Validation(
                "at least one [[error_code]] entry is required".to_string(),
            ));
        }
        if self.op.is_empty() {
            return Err(SpecError::Validation(
                "at least one [[op]] entry is required".to_string(),
            ));
        }

        let mut error_ids = BTreeSet::new();
        for ec in &self.error_code {
            if ec.id.trim().is_empty() || ec.rust.trim().is_empty() || ec.js.trim().is_empty() {
                return Err(SpecError::Validation(format!(
                    "error_code `{}` has empty id/rust/js",
                    ec.id
                )));
            }
            if !error_ids.insert(ec.id.as_str()) {
                return Err(SpecError::Validation(format!(
                    "duplicate error_code `{}`",
                    ec.id
                )));
            }
        }

        let mut declared_types = BTreeMap::new();
        for ty in &self.types {
            if ty.name.trim().is_empty() {
                return Err(SpecError::Validation("empty [[type]].name".to_string()));
            }
            if declared_types.insert(ty.name.as_str(), ty).is_some() {
                return Err(SpecError::Validation(format!(
                    "duplicate [[type]] `{}`",
                    ty.name
                )));
            }
            match ty.kind {
                TypeKind::Newtype => {
                    if ty.inner.as_deref() != Some("string") {
                        return Err(SpecError::Validation(format!(
                            "newtype `{}` must set inner = \"string\"",
                            ty.name
                        )));
                    }
                }
                TypeKind::Enum => {
                    if ty.variants.is_empty() {
                        return Err(SpecError::Validation(format!(
                            "enum `{}` must declare at least one variant",
                            ty.name
                        )));
                    }
                }
                TypeKind::Struct => {}
            }
        }

        for ty in &self.types {
            if ty.kind == TypeKind::Struct {
                let mut fnames = BTreeSet::new();
                for f in &ty.fields {
                    if !fnames.insert(f.name.as_str()) {
                        return Err(SpecError::Validation(format!(
                            "duplicate field `{}` in struct `{}`",
                            f.name, ty.name
                        )));
                    }
                    validate_type_expr(&f.ty, &declared_types).map_err(|msg| {
                        SpecError::Validation(format!("in type `{}.{}`: {msg}", ty.name, f.name))
                    })?;
                }
            }
        }

        let mut op_ids = BTreeSet::new();
        let mut rust_names = BTreeSet::new();
        let mut js_names = BTreeSet::new();

        for op in &self.op {
            if !op_ids.insert(op.id.as_str()) {
                return Err(SpecError::Validation(format!("duplicate op `{}`", op.id)));
            }
            if !rust_names.insert(op.rust.as_str()) {
                return Err(SpecError::Validation(format!(
                    "duplicate op rust symbol `{}`",
                    op.rust
                )));
            }
            if !js_names.insert(op.js.as_str()) {
                return Err(SpecError::Validation(format!(
                    "duplicate op js symbol `{}`",
                    op.js
                )));
            }
            if op.bindings.is_empty() || op.bindings.iter().any(|b| b != "host_rpc") {
                return Err(SpecError::Validation(format!(
                    "op `{}` has unsupported bindings {:?} (expected [\"host_rpc\"])",
                    op.id, op.bindings
                )));
            }
            if !op.js.starts_with("mud.") && !op.js.starts_with("img.") {
                return Err(SpecError::Validation(format!(
                    "op `{}` js path `{}` must start with `mud.` or `img.`",
                    op.id, op.js
                )));
            }
            let mut seen_params = BTreeSet::new();
            let mut saw_optional = false;
            for p in &op.params {
                if !seen_params.insert(p.name.as_str()) {
                    return Err(SpecError::Validation(format!(
                        "op `{}` has duplicate param `{}`",
                        op.id, p.name
                    )));
                }
                if saw_optional && !p.optional {
                    return Err(SpecError::Validation(format!(
                        "op `{}` has required param `{}` after optional param",
                        op.id, p.name
                    )));
                }
                if p.optional {
                    saw_optional = true;
                }
                validate_type_expr(&p.ty, &declared_types).map_err(|msg| {
                    SpecError::Validation(format!("in op `{}` param `{}`: {msg}", op.id, p.name))
                })?;
            }
            validate_type_expr(&op.returns, &declared_types).map_err(|msg| {
                SpecError::Validation(format!("in op `{}` returns: {msg}", op.id))
            })?;
            for err in &op.errors {
                if !error_ids.contains(err.as_str()) {
                    return Err(SpecError::Validation(format!(
                        "op `{}` references unknown error code `{err}`",
                        op.id
                    )));
                }
            }
            if op.conformance.is_empty() {
                return Err(SpecError::Validation(format!(
                    "op `{}` must declare at least one conformance fixture",
                    op.id
                )));
            }
        }

        let mut excluded_rust = BTreeSet::new();
        for ex in &self.excluded {
            if ex.rust.trim().is_empty() || ex.reason.trim().is_empty() {
                return Err(SpecError::Validation(
                    "[[excluded]] entries require non-empty rust and reason".to_string(),
                ));
            }
            if !excluded_rust.insert(ex.rust.as_str()) {
                return Err(SpecError::Validation(format!(
                    "duplicate [[excluded]] rust entry `{}`",
                    ex.rust
                )));
            }
        }

        Ok(())
    }

    /// Returns the `[[excluded]]` set of Rust item names.
    pub fn excluded_rust_set(&self) -> BTreeSet<&str> {
        self.excluded.iter().map(|e| e.rust.as_str()).collect()
    }
}

fn validate_type_expr(ty: &str, declared: &BTreeMap<&str, &TypeSpec>) -> Result<(), String> {
    let t = ty.trim();
    if matches!(
        t,
        "string" | "bool" | "u32" | "u64" | "i64" | "f64" | "JsonValue"
    ) {
        return Ok(());
    }
    if let Some(inner) = t.strip_prefix("Vec<").and_then(|s| s.strip_suffix('>')) {
        return validate_type_expr(inner, declared);
    }
    if let Some(inner) = t.strip_prefix("Map<").and_then(|s| s.strip_suffix('>')) {
        let Some((k, v)) = split_top_level_comma(inner) else {
            return Err(format!("malformed Map type `{t}`"));
        };
        validate_type_expr(k, declared)?;
        return validate_type_expr(v, declared);
    }
    if declared.contains_key(t) {
        return Ok(());
    }
    Err(format!("unknown type `{t}`"))
}

pub(crate) fn split_top_level_comma(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let (left, right) = s.split_at(idx);
                return Some((left.trim(), right[1..].trim()));
            }
            _ => {}
        }
    }
    None
}
