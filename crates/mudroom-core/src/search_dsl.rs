//! Zero-I/O Mudroom Search Query DSL tokenizer, recursive-descent parser, and AST.

use std::fmt;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// Maximum permitted boolean/parenthesis nesting depth in a parsed search query.
pub const MAX_QUERY_DEPTH: usize = 32;

/// Byte-offset span in the original query string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextSpan {
    /// Inclusive start byte offset.
    pub start: usize,
    /// Exclusive end byte offset.
    pub end: usize,
}

impl TextSpan {
    /// Creates a span `[start, end)`.
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

/// Actionable parse error carrying byte span and optional fix hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub struct SearchParseError {
    /// Human-readable error message.
    pub message: String,
    /// Offending byte span in the input query.
    pub span: TextSpan,
    /// Optional actionable suggestion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl SearchParseError {
    /// Constructs a new [`SearchParseError`].
    pub fn new(message: impl Into<String>, span: TextSpan, hint: Option<String>) -> Self {
        Self {
            message: message.into(),
            span,
            hint,
        }
    }

    /// Formats the error with an underlined source snippet against `input`.
    pub fn format_with_input(&self, input: &str) -> String {
        let len = input.len();
        let mut start = self.span.start.min(len);
        while start > 0 && !input.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = self.span.end.min(len).max(start);
        while end < len && !input.is_char_boundary(end) {
            end += 1;
        }
        let col = input[..start].chars().count() + 1;
        let width = input[start..end].chars().count().max(1);
        let mut out = format!("query parse error at column {col}: {}", self.message);
        if !input.is_empty() {
            let pad = " ".repeat(col - 1);
            let carets = "^".repeat(width);
            out.push_str(&format!("\n  {input}\n  {pad}{carets}"));
        }
        if let Some(ref hint) = self.hint {
            out.push_str(&format!("\nhint: {hint}"));
        }
        out
    }
}

impl fmt::Display for SearchParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (bytes {}..{})",
            self.message, self.span.start, self.span.end
        )?;
        if let Some(ref hint) = self.hint {
            write!(f, "; hint: {hint}")?;
        }
        Ok(())
    }
}

/// Comparison operator for numeric, timestamp, and typed keyword queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CmpOp {
    /// `<`
    Lt,
    /// `<=`
    Lte,
    /// `=`
    Eq,
    /// `!=`
    Neq,
    /// `>=`
    Gte,
    /// `>`
    Gt,
}

impl CmpOp {
    /// Canonical symbol representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Eq => "=",
            Self::Neq => "!=",
            Self::Gte => ">=",
            Self::Gt => ">",
        }
    }
}

impl fmt::Display for CmpOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Provenance qualifier (`@human`, `@auto`, `@rejected`, `source:...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceQual {
    /// Human-authored or human-confirmed assertion.
    Human,
    /// Machine/pipeline auto-generated assertion.
    Auto,
    /// User-dismissed tombstone.
    Rejected,
}

impl ProvenanceQual {
    /// Canonical lowercase representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Auto => "auto",
            Self::Rejected => "rejected",
        }
    }
}

/// Structural asset field checks (`has:...` / `missing:...`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldPresence {
    /// GPS coordinates (`asset.metadata.gps` or `geo|coords`).
    Gps,
    /// Face/object regions (`region|*` or `pass|face_count > 0`).
    Regions,
    /// Asset title (`dc:title`).
    Title,
    /// Asset caption/description (`dc:description`).
    Description,
    /// Any active keyword or typed tag.
    Tags,
    /// Capture timestamp.
    CaptureTime,
    /// Camera make or model.
    Camera,
    /// Lens model.
    Lens,
    /// Color label.
    ColorLabel,
    /// At least one physical replica binding.
    Location,
    /// At least one present/online physical replica binding.
    PresentLocation,
    /// Arbitrary typed tag key (`namespace|name` or `namespace.name`).
    Named(String),
}

/// Leaf query predicate produced by [`parse_query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "term", rename_all = "snake_case")]
pub enum QueryTerm {
    /// Free-text or quoted-phrase search across indexed fields.
    Text {
        /// Raw text or unquoted phrase content.
        text: String,
        /// Whether the input was double-quoted.
        quoted: bool,
    },
    /// Hierarchical keyword tag (`tag:Place|Japan`, `tag:Place|Japan|*`, `#street`).
    Tag {
        /// Tag path string (`A|B|C`).
        path: String,
        /// `true` for subtree match (`|*` or `#` shorthand), `false` for exact match.
        subtree: bool,
        /// Optional `@human` / `@auto` / `@rejected` qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Person match (`person:Alice`, `person:"Alice Kim"`, `person:*`, `person:Alice@human`).
    Person {
        /// Name, person ID, `*`, or `unassigned`.
        query: String,
        /// Optional `@human` / `@auto` / `@rejected` qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Star rating comparison (`rating:>=4`, `rating:5`, `rating:-1`).
    RatingCmp {
        /// Comparison operator.
        op: CmpOp,
        /// Star rating in `-1..=5`.
        value: i8,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Star rating range (`rating:3..5`, `rating:3..<5`).
    RatingRange {
        /// Inclusive lower bound (`-1..=5`).
        min: i8,
        /// Upper bound (`-1..=5`).
        max: i8,
        /// Whether `max` is inclusive (`..`) vs exclusive (`..<`).
        end_inclusive: bool,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Culling pick/reject flag (`flag:pick`, `flag:!=reject`).
    FlagCmp {
        /// Comparison operator (`Eq` or `Neq`).
        op: CmpOp,
        /// Normalized flag string (`none`, `pick`, `reject`).
        value: String,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Color label (`color:green`, `label:!=red`).
    ColorCmp {
        /// Comparison operator (`Eq` or `Neq`).
        op: CmpOp,
        /// Color label text.
        value: String,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Camera make/model substring (`camera:nikon`, `exif.camera:"Z 9"`).
    Camera {
        /// Substring query.
        text: String,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Lens model substring (`lens:35mm`, `exif.lens:nikkor`).
    Lens {
        /// Substring query.
        text: String,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Collection name or ID (`col:"Kyoto Selects"`).
    Collection {
        /// Collection name or ID.
        name: String,
    },
    /// Location endpoint prefix or path substring (`loc:s3://`, `loc:day1`).
    Location {
        /// Endpoint URI prefix or location substring.
        pattern: String,
    },
    /// Physical replica copy count comparison (`copies:>=2`).
    CopiesCmp {
        /// Comparison operator.
        op: CmpOp,
        /// Copy count.
        count: u32,
    },
    /// Physical replica copy count range (`copies:1..3`).
    CopiesRange {
        /// Lower bound.
        min: u32,
        /// Upper bound.
        max: u32,
        /// Whether `max` is inclusive (`..`) vs exclusive (`..<`).
        end_inclusive: bool,
    },
    /// Online/present physical replica check (`online:true`, `online:false`).
    Online(bool),
    /// Geo proximity filter (`near:35.0116,135.7681:10km`).
    Near {
        /// Latitude in `-90..=90`.
        lat: f64,
        /// Longitude in `-180..=180`.
        lon: f64,
        /// Radius in meters (`> 0`).
        radius_meters: f64,
    },
    /// Provenance filter (`source:human`, `source:auto`, `@human`, `@auto`).
    Source {
        /// Optional namespace filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        /// Provenance kind.
        kind: ProvenanceQual,
    },
    /// Auto-tag confidence comparison (`confidence:<0.75`).
    ConfidenceCmp {
        /// Comparison operator.
        op: CmpOp,
        /// Confidence threshold in `0.0..=1.0`.
        value: f32,
    },
    /// Auto-tag confidence range (`confidence:0.5..0.9`).
    ConfidenceRange {
        /// Lower bound in `0.0..=1.0`.
        min: f32,
        /// Upper bound in `0.0..=1.0`.
        max: f32,
        /// Whether `max` is inclusive.
        end_inclusive: bool,
    },
    /// Structural presence/missing check (`has:gps`, `missing:location`).
    HasField {
        /// Target field.
        field: FieldPresence,
        /// `true` for `has:...`, `false` for `missing:...`.
        present: bool,
    },
    /// Typed numeric tag comparison (`iso:<800`, `f:<=2.8`, `exif.iso:>=1600`, `pass.unnamed_faces:>0`).
    TypedNumberCmp {
        /// Tag namespace (e.g. `exif`, `cull`, `pass`, `semantic`).
        namespace: String,
        /// Tag name within namespace.
        name: String,
        /// Comparison operator.
        op: CmpOp,
        /// Finite numeric value.
        value: f64,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Typed numeric tag range (`focal_mm:35..85`, `iso:100..<1600`).
    TypedNumberRange {
        /// Tag namespace.
        namespace: String,
        /// Tag name.
        name: String,
        /// Inclusive lower bound.
        min: f64,
        /// Upper bound.
        max: f64,
        /// Whether `max` is inclusive (`..`) vs exclusive (`..<`).
        end_inclusive: bool,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Typed timestamp tag comparison (`captured:>=2026-06-01`, `time.ingested:<2026-07-01`).
    TypedTimestampCmp {
        /// Tag namespace (`time` or custom).
        namespace: String,
        /// Tag name (`captured`, etc.).
        name: String,
        /// Comparison operator.
        op: CmpOp,
        /// UTC epoch milliseconds.
        utc_ms: i64,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Typed timestamp range (`captured:2026-06-01..2026-06-30`, `captured:2026-06-15`).
    TypedTimestampRange {
        /// Tag namespace.
        namespace: String,
        /// Tag name.
        name: String,
        /// Inclusive start UTC epoch milliseconds.
        start_utc_ms: Option<i64>,
        /// End UTC epoch milliseconds.
        end_utc_ms: Option<i64>,
        /// Whether `end_utc_ms` is inclusive.
        end_inclusive: bool,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
    /// Typed keyword tag comparison (`geo.country:Japan`, `semantic.scene:beach`).
    TypedKeyword {
        /// Tag namespace.
        namespace: String,
        /// Tag name.
        name: String,
        /// Comparison operator (`Eq` or `Neq`).
        op: CmpOp,
        /// Keyword value.
        value: String,
        /// Whether `|*` subtree matching was requested.
        subtree: bool,
        /// Optional provenance qualifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<ProvenanceQual>,
    },
}

/// Recursive boolean query AST.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "arg", rename_all = "snake_case")]
pub enum QueryExpr {
    /// Logical conjunction.
    And(Vec<QueryExpr>),
    /// Logical disjunction.
    Or(Vec<QueryExpr>),
    /// Logical negation.
    Not(Box<QueryExpr>),
    /// Leaf term.
    Term(QueryTerm),
}

impl QueryExpr {
    /// Computes the maximum AST nesting depth (`0` for a single leaf `Term`).
    pub fn depth(&self) -> usize {
        match self {
            Self::Term(_) => 0,
            Self::Not(inner) => 1 + inner.depth(),
            Self::And(items) | Self::Or(items) => {
                1 + items.iter().map(Self::depth).max().unwrap_or(0)
            }
        }
    }
}

/// Top-level parsed search query AST produced by [`parse_query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedQuery {
    /// Root expression (`None` when input is empty or whitespace-only).
    pub root: Option<QueryExpr>,
    /// Original raw input string.
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokKind {
    LParen,
    RParen,
    And,
    Or,
    Not,
    Word {
        text: String,
        whole_quoted: bool,
        had_quotes: bool,
    },
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    span: TextSpan,
}

fn tokenize(input: &str) -> Result<Vec<Token>, SearchParseError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < len {
        let ch = input[i..].chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if ch == '(' {
            tokens.push(Token {
                kind: TokKind::LParen,
                span: TextSpan::new(i, i + 1),
            });
            i += 1;
            continue;
        }
        if ch == ')' {
            tokens.push(Token {
                kind: TokKind::RParen,
                span: TextSpan::new(i, i + 1),
            });
            i += 1;
            continue;
        }
        // Unary `-` prefix only when followed immediately by `(`, `"`, `#`, `@`, `_`, or alphanumeric
        // (avoids breaking `---` punctuation searches).
        if ch == '-'
            && i + 1 < len
            && let Some(next_ch) = input[i + 1..].chars().next()
            && (next_ch == '('
                || next_ch == '"'
                || next_ch == '#'
                || next_ch == '@'
                || next_ch == '_'
                || next_ch.is_alphanumeric())
        {
            tokens.push(Token {
                kind: TokKind::Not,
                span: TextSpan::new(i, i + 1),
            });
            i += 1;
            continue;
        }

        if ch == '"' {
            let start = i;
            let (content, next_i) = scan_quoted(input, i)?;
            // If immediately followed by non-whitespace/non-paren (e.g. `"foo"@human`), keep scanning as compound word;
            // otherwise it's a whole-quoted phrase literal.
            let next_c = input[next_i..].chars().next();
            if next_c.is_none_or(|c| c.is_whitespace() || c == '(' || c == ')') {
                tokens.push(Token {
                    kind: TokKind::Word {
                        text: content,
                        whole_quoted: true,
                        had_quotes: true,
                    },
                    span: TextSpan::new(start, next_i),
                });
                i = next_i;
                continue;
            }
            let mut buf = content;
            i = next_i;
            while i < len {
                let c = input[i..].chars().next().unwrap_or('\0');
                if c.is_whitespace() || c == '(' || c == ')' {
                    break;
                }
                if c == '"' {
                    let (seg, ni) = scan_quoted(input, i)?;
                    buf.push_str(&seg);
                    i = ni;
                } else {
                    buf.push(c);
                    i += c.len_utf8();
                }
            }
            tokens.push(Token {
                kind: TokKind::Word {
                    text: buf,
                    whole_quoted: false,
                    had_quotes: true,
                },
                span: TextSpan::new(start, i),
            });
            continue;
        }

        // General unquoted word/clause, which may embed quoted segments after `:` (e.g. `person:"Alice Kim"@human`).
        let start = i;
        let mut buf = String::new();
        let mut had_quotes = false;
        while i < len {
            let c = input[i..].chars().next().unwrap_or('\0');
            if c.is_whitespace() || c == '(' || c == ')' {
                break;
            }
            if c == '"' {
                had_quotes = true;
                let (content, next_i) = scan_quoted(input, i)?;
                buf.push_str(&content);
                i = next_i;
            } else {
                buf.push(c);
                i += c.len_utf8();
            }
        }
        let span = TextSpan::new(start, i);
        if !had_quotes {
            match buf.as_str() {
                "AND" => {
                    tokens.push(Token {
                        kind: TokKind::And,
                        span,
                    });
                    continue;
                }
                "OR" => {
                    tokens.push(Token {
                        kind: TokKind::Or,
                        span,
                    });
                    continue;
                }
                "NOT" => {
                    tokens.push(Token {
                        kind: TokKind::Not,
                        span,
                    });
                    continue;
                }
                _ => {}
            }
        }
        tokens.push(Token {
            kind: TokKind::Word {
                text: buf,
                whole_quoted: false,
                had_quotes,
            },
            span,
        });
    }

    Ok(tokens)
}

fn scan_quoted(input: &str, open_quote_idx: usize) -> Result<(String, usize), SearchParseError> {
    let mut i = open_quote_idx + 1;
    let len = input.len();
    let mut out = String::new();
    while i < len {
        let c = input[i..].chars().next().unwrap_or('\0');
        if c == '"' {
            return Ok((out, i + 1));
        }
        if c == '\\' {
            let esc_idx = i + 1;
            if esc_idx >= len {
                return Err(SearchParseError::new(
                    "unterminated escape sequence in quoted string",
                    TextSpan::new(open_quote_idx, len),
                    Some("close the quote with `\"`".to_owned()),
                ));
            }
            let esc = input[esc_idx..].chars().next().unwrap_or('\0');
            if esc == '"' || esc == '\\' {
                out.push(esc);
            } else {
                out.push('\\');
                out.push(esc);
            }
            i = esc_idx + esc.len_utf8();
            continue;
        }
        out.push(c);
        i += c.len_utf8();
    }
    Err(SearchParseError::new(
        "unterminated quoted string",
        TextSpan::new(open_quote_idx, len),
        Some("add a closing `\"`".to_owned()),
    ))
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        if self.pos < self.tokens.len() {
            let t = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(t)
        } else {
            None
        }
    }

    fn parse_or(&mut self, rec_depth: usize) -> Result<QueryExpr, SearchParseError> {
        if rec_depth > MAX_QUERY_DEPTH {
            let span = self.peek().map_or(TextSpan::new(0, 0), |t| t.span);
            return Err(SearchParseError::new(
                format!("query nesting exceeds {MAX_QUERY_DEPTH} levels"),
                span,
                Some("simplify parenthesized or negated sub-expressions".to_owned()),
            ));
        }
        let first = self.parse_and(rec_depth)?;
        let mut branches = vec![first];
        while let Some(tok) = self.peek() {
            if tok.kind == TokKind::Or {
                let op_span = tok.span;
                self.next();
                if self.peek().is_none()
                    || matches!(
                        self.peek().map(|t| &t.kind),
                        Some(TokKind::RParen | TokKind::Or | TokKind::And)
                    )
                {
                    return Err(SearchParseError::new(
                        "expected query expression after `OR`",
                        op_span,
                        Some("add a search term on the right-hand side of `OR`".to_owned()),
                    ));
                }
                let rhs = self.parse_and(rec_depth)?;
                if let QueryExpr::Or(more) = rhs {
                    branches.extend(more);
                } else {
                    branches.push(rhs);
                }
            } else {
                break;
            }
        }
        if branches.len() == 1 {
            Ok(branches.remove(0))
        } else {
            Ok(QueryExpr::Or(branches))
        }
    }

    fn parse_and(&mut self, rec_depth: usize) -> Result<QueryExpr, SearchParseError> {
        let first = self.parse_not(rec_depth)?;
        let mut terms = vec![first];
        while let Some(tok) = self.peek() {
            let op_span = tok.span;
            match tok.kind {
                TokKind::And => {
                    self.next();
                    if self.peek().is_none()
                        || matches!(
                            self.peek().map(|t| &t.kind),
                            Some(TokKind::RParen | TokKind::Or | TokKind::And)
                        )
                    {
                        return Err(SearchParseError::new(
                            "expected query expression after `AND`",
                            op_span,
                            Some("add a search term after `AND`".to_owned()),
                        ));
                    }
                    let rhs = self.parse_not(rec_depth)?;
                    push_and(&mut terms, rhs);
                }
                TokKind::LParen | TokKind::Not | TokKind::Word { .. } => {
                    let rhs = self.parse_not(rec_depth)?;
                    push_and(&mut terms, rhs);
                }
                TokKind::Or | TokKind::RParen => break,
            }
        }
        if terms.len() == 1 {
            Ok(terms.remove(0))
        } else {
            Ok(QueryExpr::And(terms))
        }
    }

    fn parse_not(&mut self, rec_depth: usize) -> Result<QueryExpr, SearchParseError> {
        if let Some(tok) = self.peek()
            && tok.kind == TokKind::Not
        {
            let span = tok.span;
            self.next();
            if self.peek().is_none()
                || matches!(
                    self.peek().map(|t| &t.kind),
                    Some(TokKind::RParen | TokKind::Or | TokKind::And)
                )
            {
                return Err(SearchParseError::new(
                    "expected query expression after negation",
                    span,
                    Some("place a term or `(...)` immediately after `-` or `NOT`".to_owned()),
                ));
            }
            if rec_depth + 1 > MAX_QUERY_DEPTH {
                return Err(SearchParseError::new(
                    format!("query nesting exceeds {MAX_QUERY_DEPTH} levels"),
                    span,
                    Some("reduce nested negations".to_owned()),
                ));
            }
            let inner = self.parse_not(rec_depth + 1)?;
            return Ok(QueryExpr::Not(Box::new(inner)));
        }
        self.parse_primary(rec_depth)
    }

    fn parse_primary(&mut self, rec_depth: usize) -> Result<QueryExpr, SearchParseError> {
        let Some(tok) = self.next() else {
            return Err(SearchParseError::new(
                "unexpected end of query",
                TextSpan::new(0, 0),
                None,
            ));
        };
        match tok.kind {
            TokKind::LParen => {
                if let Some(next_tok) = self.peek()
                    && next_tok.kind == TokKind::RParen
                {
                    return Err(SearchParseError::new(
                        "empty parenthesized group `()`",
                        TextSpan::new(tok.span.start, next_tok.span.end),
                        Some("put a search expression inside `(...)`".to_owned()),
                    ));
                }
                if self.peek().is_none() {
                    return Err(SearchParseError::new(
                        "unclosed `(`",
                        tok.span,
                        Some("add a matching `)`".to_owned()),
                    ));
                }
                let inner = self.parse_or(rec_depth + 1)?;
                match self.next() {
                    Some(close) if close.kind == TokKind::RParen => Ok(inner),
                    Some(other) => Err(SearchParseError::new(
                        "expected closing `)`",
                        other.span,
                        Some("close the `(` opened earlier".to_owned()),
                    )),
                    None => Err(SearchParseError::new(
                        "unclosed `(`",
                        tok.span,
                        Some("add a matching `)`".to_owned()),
                    )),
                }
            }
            TokKind::RParen => Err(SearchParseError::new(
                "unexpected closing `)` with no matching `(`",
                tok.span,
                Some("remove the extra `)` or add an opening `(`".to_owned()),
            )),
            TokKind::And | TokKind::Or => Err(SearchParseError::new(
                "unexpected binary operator with no left-hand term",
                tok.span,
                Some("provide a search term before `AND` / `OR`".to_owned()),
            )),
            TokKind::Not => Err(SearchParseError::new(
                "unexpected negation operator",
                tok.span,
                None,
            )),
            TokKind::Word {
                text,
                whole_quoted,
                had_quotes,
            } => parse_word_expr(&text, whole_quoted, had_quotes, tok.span),
        }
    }
}

fn push_and(terms: &mut Vec<QueryExpr>, expr: QueryExpr) {
    if let QueryExpr::And(more) = expr {
        terms.extend(more);
    } else {
        terms.push(expr);
    }
}

/// Parses a Mudroom search DSL string into a [`ParsedQuery`] AST without performing any I/O.
pub fn parse_query(input: &str) -> Result<ParsedQuery, SearchParseError> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Ok(ParsedQuery {
            root: None,
            raw: input.to_owned(),
        });
    }
    let mut parser = Parser { tokens, pos: 0 };
    let root = parser.parse_or(0)?;
    if let Some(extra) = parser.peek() {
        return Err(SearchParseError::new(
            "unexpected trailing token",
            extra.span,
            Some("check for unmatched `)` or missing operator".to_owned()),
        ));
    }
    let depth = root.depth();
    if depth > MAX_QUERY_DEPTH {
        return Err(SearchParseError::new(
            format!("query nesting depth {depth} exceeds maximum {MAX_QUERY_DEPTH}"),
            TextSpan::new(0, input.len()),
            Some(format!(
                "reduce nested parentheses/negations to at most {MAX_QUERY_DEPTH} levels"
            )),
        ));
    }
    Ok(ParsedQuery {
        root: Some(root),
        raw: input.to_owned(),
    })
}

fn strip_provenance_suffix(raw: &str) -> (&str, Option<ProvenanceQual>) {
    if let Some(base) = raw.strip_suffix("@human") {
        (base, Some(ProvenanceQual::Human))
    } else if let Some(base) = raw.strip_suffix("@auto") {
        (base, Some(ProvenanceQual::Auto))
    } else if let Some(base) = raw.strip_suffix("@rejected") {
        (base, Some(ProvenanceQual::Rejected))
    } else {
        (raw, None)
    }
}

fn split_cmp_op(raw: &str) -> (CmpOp, &str) {
    if let Some(rest) = raw.strip_prefix("<=") {
        (CmpOp::Lte, rest)
    } else if let Some(rest) = raw.strip_prefix(">=") {
        (CmpOp::Gte, rest)
    } else if let Some(rest) = raw.strip_prefix("!=") {
        (CmpOp::Neq, rest)
    } else if let Some(rest) = raw.strip_prefix("==") {
        (CmpOp::Eq, rest)
    } else if let Some(rest) = raw.strip_prefix('<') {
        (CmpOp::Lt, rest)
    } else if let Some(rest) = raw.strip_prefix('>') {
        (CmpOp::Gt, rest)
    } else if let Some(rest) = raw.strip_prefix('=') {
        (CmpOp::Eq, rest)
    } else {
        (CmpOp::Eq, raw)
    }
}

fn split_range(raw: &str) -> Option<(&str, &str, bool)> {
    if let Some((a, b)) = raw.split_once("..<") {
        Some((a, b, false))
    } else if let Some((a, b)) = raw.split_once("..") {
        Some((a, b, true))
    } else {
        None
    }
}

fn parse_number_expr(raw: &str, span: TextSpan, label: &str) -> Result<f64, SearchParseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SearchParseError::new(
            format!("missing numeric value for `{label}`"),
            span,
            Some(format!("example: `{label}:100` or `{label}:>=100`")),
        ));
    }
    // Support shutter fraction syntax like `1/250`.
    if let Some((num_s, den_s)) = trimmed.split_once('/') {
        let num: f64 = num_s.trim().parse().map_err(|_| {
            SearchParseError::new(
                format!("invalid numerator '{num_s}' in `{label}` fraction"),
                span,
                None,
            )
        })?;
        let den: f64 = den_s.trim().parse().map_err(|_| {
            SearchParseError::new(
                format!("invalid denominator '{den_s}' in `{label}` fraction"),
                span,
                None,
            )
        })?;
        if !num.is_finite() || !den.is_finite() || den == 0.0 {
            return Err(SearchParseError::new(
                format!(
                    "invalid fraction '{trimmed}' for `{label}` (division by zero or non-finite)"
                ),
                span,
                None,
            ));
        }
        let val = num / den;
        if !val.is_finite() {
            return Err(SearchParseError::new(
                format!("non-finite numeric value for `{label}`"),
                span,
                None,
            ));
        }
        return Ok(val);
    }
    let val: f64 = trimmed.parse().map_err(|_| {
        SearchParseError::new(
            format!("expected finite number for `{label}`, got '{trimmed}'"),
            span,
            Some(format!("use e.g. `{label}:>=100` or `{label}:100..800`")),
        )
    })?;
    if !val.is_finite() {
        return Err(SearchParseError::new(
            format!("`{label}` rejects NaN/infinity"),
            span,
            None,
        ));
    }
    Ok(val)
}

#[derive(Debug, Clone, Copy)]
enum ParsedTimestamp {
    Exact(i64),
    Span { start_ms: i64, end_excl_ms: i64 },
}

fn parse_timestamp_spec(raw: &str, span: TextSpan) -> Result<ParsedTimestamp, SearchParseError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(SearchParseError::new(
            "missing timestamp value",
            span,
            Some("use `YYYY-MM-DD` or RFC-3339 `2026-06-15T12:00:00Z`".to_owned()),
        ));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(ParsedTimestamp::Exact(dt.timestamp_millis()));
    }
    for fmt in [
        "%Y:%m:%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y:%m:%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(ParsedTimestamp::Exact(
                Utc.from_utc_datetime(&ndt).timestamp_millis(),
            ));
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let start_dt = d
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| SearchParseError::new("invalid calendar date", span, None))?;
        let next_d = d
            .succ_opt()
            .ok_or_else(|| SearchParseError::new("calendar date out of range", span, None))?;
        let end_dt = next_d
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| SearchParseError::new("invalid calendar date", span, None))?;
        return Ok(ParsedTimestamp::Span {
            start_ms: Utc.from_utc_datetime(&start_dt).timestamp_millis(),
            end_excl_ms: Utc.from_utc_datetime(&end_dt).timestamp_millis(),
        });
    }
    // `YYYY-MM`
    if s.len() == 7
        && s.as_bytes()[4] == b'-'
        && let Ok(y) = s[..4].parse::<i32>()
        && let Ok(m) = s[5..7].parse::<u32>()
        && let Some(start_d) = NaiveDate::from_ymd_opt(y, m, 1)
    {
        let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
        if let Some(end_d) = NaiveDate::from_ymd_opt(ny, nm, 1)
            && let (Some(sdt), Some(edt)) =
                (start_d.and_hms_opt(0, 0, 0), end_d.and_hms_opt(0, 0, 0))
        {
            return Ok(ParsedTimestamp::Span {
                start_ms: Utc.from_utc_datetime(&sdt).timestamp_millis(),
                end_excl_ms: Utc.from_utc_datetime(&edt).timestamp_millis(),
            });
        }
    }
    // `YYYY`
    if s.len() == 4
        && s.bytes().all(|b| b.is_ascii_digit())
        && let Ok(y) = s.parse::<i32>()
        && let (Some(start_d), Some(end_d)) = (
            NaiveDate::from_ymd_opt(y, 1, 1),
            NaiveDate::from_ymd_opt(y + 1, 1, 1),
        )
        && let (Some(sdt), Some(edt)) = (start_d.and_hms_opt(0, 0, 0), end_d.and_hms_opt(0, 0, 0))
    {
        return Ok(ParsedTimestamp::Span {
            start_ms: Utc.from_utc_datetime(&sdt).timestamp_millis(),
            end_excl_ms: Utc.from_utc_datetime(&edt).timestamp_millis(),
        });
    }
    Err(SearchParseError::new(
        format!("invalid timestamp '{s}'"),
        span,
        Some(
            "expected `YYYY`, `YYYY-MM`, `YYYY-MM-DD`, EXIF `YYYY:MM:DD HH:MM:SS`, or RFC-3339"
                .to_owned(),
        ),
    ))
}

/// Parses an ISO-8601 / RFC-3339 / EXIF timestamp string into UTC epoch milliseconds.
pub fn parse_timestamp_utc_ms(raw: &str) -> Option<i64> {
    match parse_timestamp_spec(raw, TextSpan::new(0, raw.len())).ok()? {
        ParsedTimestamp::Exact(ms) | ParsedTimestamp::Span { start_ms: ms, .. } => Some(ms),
    }
}

fn parse_bool(raw: &str, span: TextSpan, label: &str) -> Result<bool, SearchParseError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Ok(true),
        "false" | "no" | "0" | "off" => Ok(false),
        other => Err(SearchParseError::new(
            format!("invalid boolean '{other}' for `{label}`"),
            span,
            Some(format!("use `{label}:true` or `{label}:false`")),
        )),
    }
}

fn parse_provenance_value(raw: &str, span: TextSpan) -> Result<ProvenanceQual, SearchParseError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "human" => Ok(ProvenanceQual::Human),
        "auto" => Ok(ProvenanceQual::Auto),
        "rejected" => Ok(ProvenanceQual::Rejected),
        other => Err(SearchParseError::new(
            format!("unknown provenance source '{other}'"),
            span,
            Some("expected `human`, `auto`, or `rejected`".to_owned()),
        )),
    }
}

fn parse_rating_i8(raw: &str, span: TextSpan) -> Result<i8, SearchParseError> {
    let v: i8 = raw.trim().parse().map_err(|_| {
        SearchParseError::new(
            format!("invalid rating '{raw}'"),
            span,
            Some("rating must be an integer in -1..=5".to_owned()),
        )
    })?;
    if !(-1..=5).contains(&v) {
        return Err(SearchParseError::new(
            format!("rating {v} out of range"),
            span,
            Some("rating must be in -1..=5".to_owned()),
        ));
    }
    Ok(v)
}

fn parse_u32_val(raw: &str, span: TextSpan, label: &str) -> Result<u32, SearchParseError> {
    raw.trim().parse::<u32>().map_err(|_| {
        SearchParseError::new(
            format!("expected non-negative integer for `{label}`, got '{raw}'"),
            span,
            None,
        )
    })
}

fn parse_near(raw: &str, span: TextSpan) -> Result<QueryTerm, SearchParseError> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 2 {
        return Err(SearchParseError::new(
            format!("invalid `near:` syntax '{raw}'"),
            span,
            Some(
                "expected `near:<lat>,<lon>:<radius><m|km|mi>`, e.g. `near:35.0116,135.7681:10km`"
                    .to_owned(),
            ),
        ));
    }
    let Some((lat_s, lon_s)) = parts[0].split_once(',') else {
        return Err(SearchParseError::new(
            format!("missing comma in coordinates '{}'", parts[0]),
            span,
            Some("expected `<lat>,<lon>`, e.g. `35.0116,135.7681`".to_owned()),
        ));
    };
    let lat: f64 = lat_s
        .trim()
        .parse()
        .map_err(|_| SearchParseError::new(format!("invalid latitude '{lat_s}'"), span, None))?;
    let lon: f64 = lon_s
        .trim()
        .parse()
        .map_err(|_| SearchParseError::new(format!("invalid longitude '{lon_s}'"), span, None))?;
    if !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
        return Err(SearchParseError::new(
            format!("latitude {lat} must be in -90..=90"),
            span,
            None,
        ));
    }
    if !lon.is_finite() || !(-180.0..=180.0).contains(&lon) {
        return Err(SearchParseError::new(
            format!("longitude {lon} must be in -180..=180"),
            span,
            None,
        ));
    }
    let dist_raw = parts[1].trim().to_ascii_lowercase();
    let (num_s, mult) = if let Some(s) = dist_raw.strip_suffix("km") {
        (s, 1000.0)
    } else if let Some(s) = dist_raw.strip_suffix("mi") {
        (s, 1609.344)
    } else if let Some(s) = dist_raw.strip_suffix('m') {
        (s, 1.0)
    } else {
        (dist_raw.as_str(), 1000.0)
    };
    let dist_val: f64 = num_s.trim().parse().map_err(|_| {
        SearchParseError::new(
            format!("invalid distance '{}' in `near:`", parts[1]),
            span,
            Some("use e.g. `10km`, `500m`, or `5mi`".to_owned()),
        )
    })?;
    let radius_meters = dist_val * mult;
    if !radius_meters.is_finite() || radius_meters <= 0.0 {
        return Err(SearchParseError::new(
            "radius in `near:` must be positive and finite",
            span,
            None,
        ));
    }
    Ok(QueryTerm::Near {
        lat,
        lon,
        radius_meters,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpectedTagKind {
    Any,
    Numeric,
    Timestamp,
}

fn parse_typed_value_expr(
    namespace: &str,
    name: &str,
    val_raw: &str,
    prov: Option<ProvenanceQual>,
    span: TextSpan,
    expected: ExpectedTagKind,
) -> Result<QueryExpr, SearchParseError> {
    let assume_numeric = expected == ExpectedTagKind::Numeric;
    let assume_timestamp = expected == ExpectedTagKind::Timestamp;
    let label = format!("{namespace}.{name}");
    if let Some((a_raw, b_raw, end_inclusive)) = split_range(val_raw) {
        if a_raw.trim().is_empty() || b_raw.trim().is_empty() {
            return Err(SearchParseError::new(
                format!("incomplete range '{val_raw}' for `{label}`"),
                span,
                Some("provide both bounds like `a..b` or `a..<b`, or use `>=a` / `<b`".to_owned()),
            ));
        }
        if assume_timestamp
            || (!assume_numeric && namespace == "time" && name != "year" && name != "hour")
            || (!assume_numeric && looks_like_date_or_ts(a_raw))
        {
            let a_ts = parse_timestamp_spec(a_raw, span)?;
            let b_ts = parse_timestamp_spec(b_raw, span)?;
            let start_ms = match a_ts {
                ParsedTimestamp::Exact(ms) | ParsedTimestamp::Span { start_ms: ms, .. } => ms,
            };
            let (end_ms, eff_inclusive) = match (b_ts, end_inclusive) {
                (ParsedTimestamp::Exact(ms), inc) => (ms, inc),
                (ParsedTimestamp::Span { end_excl_ms, .. }, true) => (end_excl_ms, false),
                (
                    ParsedTimestamp::Span {
                        start_ms: b_start, ..
                    },
                    false,
                ) => (b_start, false),
            };
            if start_ms > end_ms || (!eff_inclusive && start_ms == end_ms) {
                return Err(SearchParseError::new(
                    format!("empty or inverted timestamp range '{val_raw}'"),
                    span,
                    Some("ensure start timestamp precedes end timestamp".to_owned()),
                ));
            }
            return Ok(QueryExpr::Term(QueryTerm::TypedTimestampRange {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
                start_utc_ms: Some(start_ms),
                end_utc_ms: Some(end_ms),
                end_inclusive: eff_inclusive,
                provenance: prov,
            }));
        }
        let min = parse_number_expr(a_raw, span, &label)?;
        let max = parse_number_expr(b_raw, span, &label)?;
        if min > max || (!end_inclusive && min == max) {
            return Err(SearchParseError::new(
                format!("empty or inverted numeric range '{val_raw}' for `{label}`"),
                span,
                Some("ensure lower bound <= upper bound".to_owned()),
            ));
        }
        return Ok(QueryExpr::Term(QueryTerm::TypedNumberRange {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            min,
            max,
            end_inclusive,
            provenance: prov,
        }));
    }

    let (op, rhs) = split_cmp_op(val_raw);
    if rhs.trim().is_empty() {
        return Err(SearchParseError::new(
            format!("missing value for `{label}`"),
            span,
            Some(format!("provide a value after `{label}:`")),
        ));
    }
    if assume_timestamp
        || (!assume_numeric && namespace == "time" && name != "year" && name != "hour")
    {
        let parsed = parse_timestamp_spec(rhs, span)?;
        return match (op, parsed) {
            (
                CmpOp::Eq,
                ParsedTimestamp::Span {
                    start_ms,
                    end_excl_ms,
                },
            ) => Ok(QueryExpr::Term(QueryTerm::TypedTimestampRange {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
                start_utc_ms: Some(start_ms),
                end_utc_ms: Some(end_excl_ms),
                end_inclusive: false,
                provenance: prov,
            })),
            (
                CmpOp::Neq,
                ParsedTimestamp::Span {
                    start_ms,
                    end_excl_ms,
                },
            ) => Ok(QueryExpr::Not(Box::new(QueryExpr::Term(
                QueryTerm::TypedTimestampRange {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                    start_utc_ms: Some(start_ms),
                    end_utc_ms: Some(end_excl_ms),
                    end_inclusive: false,
                    provenance: prov,
                },
            )))),
            (CmpOp::Gt, ParsedTimestamp::Span { end_excl_ms, .. }) => {
                Ok(QueryExpr::Term(QueryTerm::TypedTimestampCmp {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                    op: CmpOp::Gte,
                    utc_ms: end_excl_ms,
                    provenance: prov,
                }))
            }
            (CmpOp::Lte, ParsedTimestamp::Span { end_excl_ms, .. }) => {
                Ok(QueryExpr::Term(QueryTerm::TypedTimestampCmp {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                    op: CmpOp::Lt,
                    utc_ms: end_excl_ms,
                    provenance: prov,
                }))
            }
            (_, ParsedTimestamp::Exact(ms) | ParsedTimestamp::Span { start_ms: ms, .. }) => {
                Ok(QueryExpr::Term(QueryTerm::TypedTimestampCmp {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                    op,
                    utc_ms: ms,
                    provenance: prov,
                }))
            }
        };
    }

    let is_finite_f64 = rhs.trim().parse::<f64>().is_ok_and(f64::is_finite);
    if assume_numeric || is_finite_f64 || !matches!(op, CmpOp::Eq | CmpOp::Neq) {
        let val = parse_number_expr(rhs, span, &label)?;
        return Ok(QueryExpr::Term(QueryTerm::TypedNumberCmp {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            op,
            value: val,
            provenance: prov,
        }));
    }

    let (kw_val, subtree) = if let Some(prefix) = rhs.strip_suffix("|*") {
        (prefix, true)
    } else {
        (rhs, false)
    };
    if kw_val.trim().is_empty() {
        return Err(SearchParseError::new(
            format!("empty keyword value for `{label}`"),
            span,
            None,
        ));
    }
    Ok(QueryExpr::Term(QueryTerm::TypedKeyword {
        namespace: namespace.to_owned(),
        name: name.to_owned(),
        op,
        value: kw_val.trim().to_owned(),
        subtree,
        provenance: prov,
    }))
}

fn looks_like_date_or_ts(raw: &str) -> bool {
    let s = raw.trim();
    let b = s.as_bytes();
    ((s.len() >= 10 && (b[4] == b'-' || b[4] == b':')) || (s.len() == 7 && b[4] == b'-'))
        && b[..4].iter().all(u8::is_ascii_digit)
}

fn parse_field_presence(raw: &str, span: TextSpan) -> Result<FieldPresence, SearchParseError> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return Err(SearchParseError::new(
            "missing field name after `has:`/`missing:`",
            span,
            Some("try `has:gps`, `has:tags`, or `missing:location`".to_owned()),
        ));
    }
    Ok(match norm.as_str() {
        "gps" | "geo" => FieldPresence::Gps,
        "region" | "regions" | "face" | "faces" => FieldPresence::Regions,
        "title" => FieldPresence::Title,
        "desc" | "description" | "caption" => FieldPresence::Description,
        "tag" | "tags" | "keyword" | "keywords" => FieldPresence::Tags,
        "captured" | "date" | "capture_time" => FieldPresence::CaptureTime,
        "camera" => FieldPresence::Camera,
        "lens" => FieldPresence::Lens,
        "color" | "label" | "color_label" => FieldPresence::ColorLabel,
        "loc" | "location" | "locations" => FieldPresence::Location,
        "online" | "present" | "present_location" => FieldPresence::PresentLocation,
        _ => FieldPresence::Named(raw.trim().to_owned()),
    })
}

fn parse_word_expr(
    raw: &str,
    whole_quoted: bool,
    had_quotes: bool,
    span: TextSpan,
) -> Result<QueryExpr, SearchParseError> {
    if whole_quoted {
        return Ok(QueryExpr::Term(QueryTerm::Text {
            text: raw.to_owned(),
            quoted: true,
        }));
    }

    // Standalone `@human` / `@auto` / `@rejected`
    if !had_quotes && raw.starts_with('@') {
        let qual = parse_provenance_value(&raw[1..], span)?;
        return Ok(QueryExpr::Term(QueryTerm::Source {
            namespace: None,
            kind: qual,
        }));
    }

    // `#street` or `#Place|Japan|*` or `#"foo bar"@human`
    if let Some(rest) = raw.strip_prefix('#') {
        let (base, prov) = strip_provenance_suffix(rest);
        let path = base.strip_suffix("|*").unwrap_or(base).trim();
        if path.is_empty() {
            return Err(SearchParseError::new(
                "empty tag after `#`",
                span,
                Some("provide a tag name like `#street` or `#Place|Japan`".to_owned()),
            ));
        }
        return Ok(QueryExpr::Term(QueryTerm::Tag {
            path: path.to_owned(),
            subtree: true,
            provenance: prov,
        }));
    }

    if let Some((key_raw, val_raw_full)) = raw.split_once(':') {
        let key_lc = key_raw.trim().to_ascii_lowercase();
        let (val_raw, prov) = strip_provenance_suffix(val_raw_full);
        if key_lc.is_empty() {
            return Ok(QueryExpr::Term(QueryTerm::Text {
                text: raw.to_owned(),
                quoted: had_quotes,
            }));
        }
        if val_raw.is_empty()
            && !matches!(
                key_lc.as_str(),
                "http" | "https" | "s3" | "gs" | "az" | "file" | "smb" | "sftp"
            )
        {
            return Err(SearchParseError::new(
                format!("missing value after `{key_raw}:`"),
                span,
                Some(format!("provide a value after `{key_raw}:`")),
            ));
        }

        // URL-like bare tokens (`s3://bucket/path`, `https://...`) should be treated as text unless explicitly prefixed with `loc:`/`endpoint:`.
        if val_raw_full.starts_with("//") {
            return Ok(QueryExpr::Term(QueryTerm::Text {
                text: raw.to_owned(),
                quoted: had_quotes,
            }));
        }

        match key_lc.as_str() {
            "tag" | "kw" => {
                let (path, subtree) = if let Some(p) = val_raw.strip_suffix("|*") {
                    (p.trim(), true)
                } else {
                    (val_raw.trim(), false)
                };
                if path.is_empty() {
                    return Err(SearchParseError::new(
                        "empty tag path",
                        span,
                        Some("use `tag:Place|Japan` or `tag:Place|Japan|*`".to_owned()),
                    ));
                }
                return Ok(QueryExpr::Term(QueryTerm::Tag {
                    path: path.to_owned(),
                    subtree,
                    provenance: prov,
                }));
            }
            "person" => {
                let q = val_raw.trim();
                if q.is_empty() {
                    return Err(SearchParseError::new(
                        "empty person query",
                        span,
                        Some("use `person:Alice` or `person:*`".to_owned()),
                    ));
                }
                return Ok(QueryExpr::Term(QueryTerm::Person {
                    query: q.to_owned(),
                    provenance: prov,
                }));
            }
            "col" | "collection" => {
                return Ok(QueryExpr::Term(QueryTerm::Collection {
                    name: val_raw.trim().to_owned(),
                }));
            }
            "loc" | "location" | "endpoint" => {
                return Ok(QueryExpr::Term(QueryTerm::Location {
                    pattern: val_raw.trim().to_owned(),
                }));
            }
            "camera" | "exif.camera" => {
                return Ok(QueryExpr::Term(QueryTerm::Camera {
                    text: val_raw.trim().to_owned(),
                    provenance: prov,
                }));
            }
            "lens" | "exif.lens" => {
                return Ok(QueryExpr::Term(QueryTerm::Lens {
                    text: val_raw.trim().to_owned(),
                    provenance: prov,
                }));
            }
            "rating" | "cull.rating" => {
                if let Some((a, b, inc)) = split_range(val_raw) {
                    let min = parse_rating_i8(a, span)?;
                    let max = parse_rating_i8(b, span)?;
                    if min > max || (!inc && min == max) {
                        return Err(SearchParseError::new(
                            format!("empty or inverted rating range '{val_raw}'"),
                            span,
                            Some("ensure lower rating <= upper rating (in -1..=5)".to_owned()),
                        ));
                    }
                    return Ok(QueryExpr::Term(QueryTerm::RatingRange {
                        min,
                        max,
                        end_inclusive: inc,
                        provenance: prov,
                    }));
                }
                let (op, rhs) = split_cmp_op(val_raw);
                let value = parse_rating_i8(rhs, span)?;
                return Ok(QueryExpr::Term(QueryTerm::RatingCmp {
                    op,
                    value,
                    provenance: prov,
                }));
            }
            "flag" | "cull.flag" => {
                let (op, rhs) = split_cmp_op(val_raw);
                if !matches!(op, CmpOp::Eq | CmpOp::Neq) {
                    return Err(SearchParseError::new(
                        format!("flag only supports `=` or `!=`, not `{op}`"),
                        span,
                        Some("use `flag:pick` or `flag:!=reject`".to_owned()),
                    ));
                }
                let norm = match rhs.trim().to_ascii_lowercase().as_str() {
                    "none" | "unflagged" | "0" => "none",
                    "pick" | "picked" | "1" => "pick",
                    "reject" | "rejected" | "-1" => "reject",
                    "any" | "*" => "any",
                    other => {
                        return Err(SearchParseError::new(
                            format!("unknown flag '{other}'"),
                            span,
                            Some("expected `pick`, `reject`, `none`, or `any`".to_owned()),
                        ));
                    }
                };
                return Ok(QueryExpr::Term(QueryTerm::FlagCmp {
                    op,
                    value: norm.to_owned(),
                    provenance: prov,
                }));
            }
            "color" | "label" | "cull.label" | "cull.color" => {
                let (op, rhs) = split_cmp_op(val_raw);
                if !matches!(op, CmpOp::Eq | CmpOp::Neq) {
                    return Err(SearchParseError::new(
                        format!("color label only supports `=` or `!=`, not `{op}`"),
                        span,
                        Some("use `color:green` or `color:!=red`".to_owned()),
                    ));
                }
                let trimmed = rhs.trim();
                if trimmed.is_empty() {
                    return Err(SearchParseError::new("empty color label", span, None));
                }
                return Ok(QueryExpr::Term(QueryTerm::ColorCmp {
                    op,
                    value: trimmed.to_owned(),
                    provenance: prov,
                }));
            }
            "iso" => {
                return parse_typed_value_expr(
                    "exif",
                    "iso",
                    val_raw,
                    prov,
                    span,
                    ExpectedTagKind::Numeric,
                );
            }
            "f" | "aperture" => {
                return parse_typed_value_expr(
                    "exif",
                    "aperture",
                    val_raw,
                    prov,
                    span,
                    ExpectedTagKind::Numeric,
                );
            }
            "focal" | "focal_mm" => {
                return parse_typed_value_expr(
                    "exif",
                    "focal_mm",
                    val_raw,
                    prov,
                    span,
                    ExpectedTagKind::Numeric,
                );
            }
            "shutter_s" | "shutter" => {
                return parse_typed_value_expr(
                    "exif",
                    "shutter_s",
                    val_raw,
                    prov,
                    span,
                    ExpectedTagKind::Numeric,
                );
            }
            "captured" | "date" => {
                return parse_typed_value_expr(
                    "time",
                    "captured",
                    val_raw,
                    prov,
                    span,
                    ExpectedTagKind::Timestamp,
                );
            }
            "unnamed_faces" => {
                return parse_typed_value_expr(
                    "pass",
                    "unnamed_faces",
                    val_raw,
                    prov,
                    span,
                    ExpectedTagKind::Numeric,
                );
            }
            "similar" => {
                return Err(SearchParseError::new(
                    "semantic vector search (`similar:`) is not yet available (requires Wave 3 embedding index)",
                    span,
                    Some("use keyword, typed-tag, or EXIF filters instead".to_owned()),
                ));
            }
            "copies" => {
                if let Some((a, b, inc)) = split_range(val_raw) {
                    let min = parse_u32_val(a, span, "copies")?;
                    let max = parse_u32_val(b, span, "copies")?;
                    if min > max || (!inc && min == max) {
                        return Err(SearchParseError::new(
                            format!("empty or inverted copies range '{val_raw}'"),
                            span,
                            None,
                        ));
                    }
                    return Ok(QueryExpr::Term(QueryTerm::CopiesRange {
                        min,
                        max,
                        end_inclusive: inc,
                    }));
                }
                let (op, rhs) = split_cmp_op(val_raw);
                let count = parse_u32_val(rhs, span, "copies")?;
                return Ok(QueryExpr::Term(QueryTerm::CopiesCmp { op, count }));
            }
            "online" => {
                return Ok(QueryExpr::Term(QueryTerm::Online(parse_bool(
                    val_raw, span, "online",
                )?)));
            }
            "near" => {
                return Ok(QueryExpr::Term(parse_near(val_raw, span)?));
            }
            "source" => {
                if let Some((ns, src)) = val_raw.split_once(':') {
                    let kind = parse_provenance_value(src, span)?;
                    return Ok(QueryExpr::Term(QueryTerm::Source {
                        namespace: Some(ns.trim().to_ascii_lowercase()),
                        kind,
                    }));
                }
                let kind = parse_provenance_value(val_raw, span)?;
                return Ok(QueryExpr::Term(QueryTerm::Source {
                    namespace: None,
                    kind,
                }));
            }
            "confidence" => {
                if let Some((a, b, inc)) = split_range(val_raw) {
                    let min_f = parse_number_expr(a, span, "confidence")?;
                    let max_f = parse_number_expr(b, span, "confidence")?;
                    if !(0.0..=1.0).contains(&min_f) || !(0.0..=1.0).contains(&max_f) {
                        return Err(SearchParseError::new(
                            "confidence bounds must be in 0.0..=1.0",
                            span,
                            None,
                        ));
                    }
                    if min_f > max_f || (!inc && min_f == max_f) {
                        return Err(SearchParseError::new(
                            format!("empty or inverted confidence range '{val_raw}'"),
                            span,
                            None,
                        ));
                    }
                    return Ok(QueryExpr::Term(QueryTerm::ConfidenceRange {
                        min: min_f as f32,
                        max: max_f as f32,
                        end_inclusive: inc,
                    }));
                }
                let (op, rhs) = split_cmp_op(val_raw);
                let v = parse_number_expr(rhs, span, "confidence")?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(SearchParseError::new(
                        format!("confidence {v} must be in 0.0..=1.0"),
                        span,
                        None,
                    ));
                }
                return Ok(QueryExpr::Term(QueryTerm::ConfidenceCmp {
                    op,
                    value: v as f32,
                }));
            }
            "has" => {
                return Ok(QueryExpr::Term(QueryTerm::HasField {
                    field: parse_field_presence(val_raw, span)?,
                    present: true,
                }));
            }
            "missing" => {
                return Ok(QueryExpr::Term(QueryTerm::HasField {
                    field: parse_field_presence(val_raw, span)?,
                    present: false,
                }));
            }
            "semantic" => {
                return parse_typed_value_expr(
                    "semantic",
                    "*",
                    val_raw,
                    prov,
                    span,
                    ExpectedTagKind::Any,
                );
            }
            _ => {
                // Namespace dot syntax: `exif.iso`, `cull.sharpness`, `geo.country`, `time.captured`, `pass.unnamed_faces`, `custom.MyScore`
                if let Some((ns_raw, name_raw)) = key_raw.trim().split_once('.') {
                    let ns = ns_raw.trim().to_ascii_lowercase();
                    let name = name_raw.trim();
                    if !ns.is_empty()
                        && !name.is_empty()
                        && ns
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    {
                        let name_lc = name.to_ascii_lowercase();
                        let expected = if matches!(
                            (ns.as_str(), name_lc.as_str()),
                            ("exif", "iso" | "aperture" | "focal_mm" | "shutter_s")
                                | ("cull", "sharpness")
                                | ("pass", "unnamed_faces" | "face_count")
                                | ("geo", "lat" | "lon")
                                | ("time", "year" | "hour")
                        ) {
                            ExpectedTagKind::Numeric
                        } else if matches!(
                            (ns.as_str(), name_lc.as_str()),
                            ("time", "captured" | "ingested")
                        ) {
                            ExpectedTagKind::Timestamp
                        } else {
                            ExpectedTagKind::Any
                        };
                        let effective_name = if expected != ExpectedTagKind::Any {
                            name_lc.as_str()
                        } else {
                            name
                        };
                        return parse_typed_value_expr(
                            &ns,
                            effective_name,
                            val_raw,
                            prov,
                            span,
                            expected,
                        );
                    }
                }
            }
        }
    }

    Ok(QueryExpr::Term(QueryTerm::Text {
        text: raw.to_owned(),
        quoted: had_quotes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_dsl_parses_empty_and_punctuation_safely() {
        let empty = parse_query("   ").unwrap();
        assert!(empty.root.is_none());

        let bang = parse_query("!!!").unwrap();
        assert_eq!(
            bang.root,
            Some(QueryExpr::Term(QueryTerm::Text {
                text: "!!!".to_owned(),
                quoted: false
            }))
        );

        let punct = parse_query("--- ||| ...").unwrap();
        assert!(matches!(punct.root, Some(QueryExpr::And(_))));
    }

    #[test]
    fn search_dsl_parses_namespaces_ranges_inequalities_and_booleans() {
        let q = parse_query(
            r#"person:"Alice Kim"@human (iso:100..<1600 OR f:<=2.8) -flag:reject captured:2026-06-01..2026-06-30 #street copies:>=2 online:true"#,
        )
        .unwrap();
        let Some(QueryExpr::And(items)) = q.root else {
            panic!("expected top-level And, got {:?}", q.root);
        };
        assert_eq!(items.len(), 7);
    }

    #[test]
    fn search_dsl_enforces_max_depth_and_actionable_errors() {
        let too_deep = format!("{}kyoto{}", "(".repeat(33), ")".repeat(33));
        let err = parse_query(&too_deep).unwrap_err();
        assert!(err.message.contains("exceeds"));

        let unclosed = parse_query("title:\"broken").unwrap_err();
        assert_eq!(unclosed.span.start, 6);
        assert!(unclosed.format_with_input("title:\"broken").contains('^'));

        let bad_rating = parse_query("rating:9").unwrap_err();
        assert!(bad_rating.message.contains("out of range"));
    }

    #[test]
    fn search_dsl_r2_edge_cases_quotes_sci_notation_nan_year_and_utf8() {
        // Whole-quoted strings containing ':' remain literal Text
        for phrase in ["\"rating:9\"", "\"tag:street\"", "\"note:\""] {
            let p = parse_query(phrase).unwrap();
            assert!(
                matches!(
                    p.root,
                    Some(QueryExpr::Term(QueryTerm::Text { quoted: true, .. }))
                ),
                "expected literal quoted Text for {phrase}, got {:?}",
                p.root
            );
        }
        // #"foo bar" parses as Tag
        let ht = parse_query("#\"foo bar\"").unwrap();
        assert!(matches!(
            ht.root,
            Some(QueryExpr::Term(QueryTerm::Tag { ref path, .. })) if path == "foo bar"
        ));

        // captured:!=2026-06-01 compiles to Not(TypedTimestampRange)
        let neq_ts = parse_query("captured:!=2026-06-01").unwrap();
        assert!(matches!(
            neq_ts.root,
            Some(QueryExpr::Not(ref inner)) if matches!(inner.as_ref(), QueryExpr::Term(QueryTerm::TypedTimestampRange { .. }))
        ));

        // shutter_s:1.0e-03..1.0e-01 compiles as TypedNumberRange
        let sci = parse_query("shutter_s:1.0e-03..1.0e-01").unwrap();
        assert!(matches!(
            sci.root,
            Some(QueryExpr::Term(QueryTerm::TypedNumberRange {
                namespace,
                name,
                ..
            })) if namespace == "exif" && name == "shutter_s"
        ));

        // geo.city:Nan & geo.place:!=US/CA parse as TypedKeyword (not NaN/fraction errors)
        let nan_city = parse_query("geo.city:Nan geo.place:!=US/CA").unwrap();
        let Some(QueryExpr::And(nan_parts)) = nan_city.root else {
            panic!("expected And");
        };
        assert_eq!(nan_parts.len(), 2);
        assert!(matches!(
            &nan_parts[0],
            QueryExpr::Term(QueryTerm::TypedKeyword { namespace, name, value, .. })
                if namespace == "geo" && name == "city" && value == "Nan"
        ));
        assert!(matches!(
            &nan_parts[1],
            QueryExpr::Term(QueryTerm::TypedKeyword { namespace, name, op, value, .. })
                if namespace == "geo" && name == "place" && *op == CmpOp::Neq && value == "US/CA"
        ));

        // -京都 tokenizes as Not(Text("京都"))
        let utf8_neg = parse_query("-京都").unwrap();
        assert!(matches!(
            utf8_neg.root,
            Some(QueryExpr::Not(ref inner)) if matches!(inner.as_ref(), QueryExpr::Term(QueryTerm::Text { text, .. }) if text == "京都")
        ));

        // time.YEAR:2026 & exif.ISO:800 normalize known schema names
        let norm_case = parse_query("time.YEAR:2026 exif.ISO:800").unwrap();
        let Some(QueryExpr::And(items)) = norm_case.root else {
            panic!("expected And");
        };
        assert!(matches!(
            &items[0],
            QueryExpr::Term(QueryTerm::TypedNumberCmp { namespace, name, .. }) if namespace == "time" && name == "year"
        ));
        assert!(matches!(
            &items[1],
            QueryExpr::Term(QueryTerm::TypedNumberCmp { namespace, name, .. }) if namespace == "exif" && name == "iso"
        ));
    }
}
