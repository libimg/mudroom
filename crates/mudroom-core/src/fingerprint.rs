use std::{fmt, sync::OnceLock};

use serde::{Deserialize, Serialize};

use crate::{Result, TransferError, parse_timestamp_utc_ms, serde_from_str};

/// Default maximum 64-bit perceptual Hamming distance (`0..=64`) for Tier 2 fingerprint confirmation.
pub const DEFAULT_PERCEPTUAL_MAX_HAMMING: u32 = 8;

/// Semantic role of a physical location or artifact attached to a canonical asset.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LocationRole {
    /// Primary original camera media (RAW, DNG, or primary master file).
    #[default]
    Original,
    /// Bit-identical replica of the original file on another drive, NAS, or cloud bucket.
    BackupCopy,
    /// Lossy editing proxy (e.g. Adobe Smart Preview DNG or proxy master).
    SmartPreview,
    /// Rendered preview or cache thumbnail (e.g. embedded/extracted JPEG preview).
    PreviewCache,
}

/// Alias emphasizing artifact-tier semantics (`Original`, `BackupCopy`, `SmartPreview`, `PreviewCache`).
pub type ArtifactRole = LocationRole;

impl LocationRole {
    /// Canonical lowercase snake_case representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::BackupCopy => "backup_copy",
            Self::SmartPreview => "smart_preview",
            Self::PreviewCache => "preview_cache",
        }
    }

    /// Returns `true` when this role holds full original bytes (`Original` or `BackupCopy`).
    pub const fn is_original_tier(self) -> bool {
        matches!(self, Self::Original | Self::BackupCopy)
    }

    /// Returns `true` when this role is a preview or proxy (`SmartPreview` or `PreviewCache`).
    pub const fn is_preview_tier(self) -> bool {
        matches!(self, Self::SmartPreview | Self::PreviewCache)
    }
}

impl fmt::Display for LocationRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

serde_from_str!(LocationRole => "location role");

fn check_clean_opt(field: &str, val: Option<&str>, max_bytes: usize) -> Result<()> {
    if let Some(s) = val
        && (s.is_empty() || s.len() > max_bytes || s.chars().any(char::is_control))
    {
        return Err(TransferError::InvalidConfig(format!(
            "invalid {field}: must be 1..={max_bytes} bytes without control characters"
        )));
    }
    Ok(())
}

fn sanitize_opt_string(slot: &mut Option<String>, max_bytes: usize) {
    let Some(raw) = slot.take() else {
        return;
    };
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return;
    }
    let truncated = if trimmed.len() <= max_bytes {
        trimmed
    } else {
        let mut end = max_bytes;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        trimmed[..end].trim_end()
    };
    if !truncated.is_empty() {
        *slot = Some(truncated.to_owned());
    }
}

/// Normalized, content-independent capture and perceptual fingerprint for cross-ingest matching.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureFingerprint {
    /// Original capture filename or basename (e.g. `"IMG_0001.CR3"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_filename: Option<String>,
    /// Capture timestamp normalized to UTC epoch milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_time_utc: Option<i64>,
    /// Camera manufacturer (`tiff:Make`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// Camera model (`tiff:Model`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    /// Camera body serial number (`aux:SerialNumber` / `exifEX:BodySerialNumber`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_serial: Option<String>,
    /// Raster width in pixels when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_width: Option<u32>,
    /// Raster height in pixels when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_height: Option<u32>,
    /// XMP `xmpMM:DocumentID`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xmp_document_id: Option<String>,
    /// XMP `xmpMM:OriginalDocumentID`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xmp_original_document_id: Option<String>,
    /// Foreign catalog persistent asset identifier (e.g. Lightroom `id_global`, Apple Photos `ZUUID`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// 64-bit horizontal difference hash (`9x8` area-averaged luma).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dhash_64: Option<u64>,
    /// 64-bit DCT perceptual hash (`32x32` area-averaged luma, top-left `8x8` DCT AC median).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phash_64: Option<u64>,
}

impl CaptureFingerprint {
    /// Returns `true` when all fingerprint fields are `None`.
    pub const fn is_empty(&self) -> bool {
        self.original_filename.is_none()
            && self.capture_time_utc.is_none()
            && self.camera_make.is_none()
            && self.camera_model.is_none()
            && self.camera_serial.is_none()
            && self.pixel_width.is_none()
            && self.pixel_height.is_none()
            && self.xmp_document_id.is_none()
            && self.xmp_original_document_id.is_none()
            && self.external_id.is_none()
            && self.dhash_64.is_none()
            && self.phash_64.is_none()
    }

    /// Validates string fields (bounded lengths, no control characters).
    pub fn validate(&self) -> Result<()> {
        check_clean_opt(
            "fingerprint.original_filename",
            self.original_filename.as_deref(),
            512,
        )?;
        check_clean_opt("fingerprint.camera_make", self.camera_make.as_deref(), 256)?;
        check_clean_opt(
            "fingerprint.camera_model",
            self.camera_model.as_deref(),
            256,
        )?;
        check_clean_opt(
            "fingerprint.camera_serial",
            self.camera_serial.as_deref(),
            256,
        )?;
        check_clean_opt(
            "fingerprint.xmp_document_id",
            self.xmp_document_id.as_deref(),
            512,
        )?;
        check_clean_opt(
            "fingerprint.xmp_original_document_id",
            self.xmp_original_document_id.as_deref(),
            512,
        )?;
        check_clean_opt("fingerprint.external_id", self.external_id.as_deref(), 512)?;
        Ok(())
    }

    /// Trims, strips control characters, drops empty values, and UTF-8-truncates string fields
    /// so untrusted EXIF/XMP inputs satisfy [`Self::validate`].
    pub fn sanitize(&mut self) {
        sanitize_opt_string(&mut self.original_filename, 512);
        sanitize_opt_string(&mut self.camera_make, 256);
        sanitize_opt_string(&mut self.camera_model, 256);
        sanitize_opt_string(&mut self.camera_serial, 256);
        sanitize_opt_string(&mut self.xmp_document_id, 512);
        sanitize_opt_string(&mut self.xmp_original_document_id, 512);
        sanitize_opt_string(&mut self.external_id, 512);
    }

    /// Fills any `None` fields in `self` from `other`.
    pub fn merge_missing(&mut self, other: &Self) {
        if self.original_filename.is_none() {
            self.original_filename.clone_from(&other.original_filename);
        }
        if self.capture_time_utc.is_none() {
            self.capture_time_utc = other.capture_time_utc;
        }
        if self.camera_make.is_none() {
            self.camera_make.clone_from(&other.camera_make);
        }
        if self.camera_model.is_none() {
            self.camera_model.clone_from(&other.camera_model);
        }
        if self.camera_serial.is_none() {
            self.camera_serial.clone_from(&other.camera_serial);
        }
        if self.pixel_width.is_none() {
            self.pixel_width = other.pixel_width;
        }
        if self.pixel_height.is_none() {
            self.pixel_height = other.pixel_height;
        }
        if self.xmp_document_id.is_none() {
            self.xmp_document_id.clone_from(&other.xmp_document_id);
        }
        if self.xmp_original_document_id.is_none() {
            self.xmp_original_document_id
                .clone_from(&other.xmp_original_document_id);
        }
        if self.external_id.is_none() {
            self.external_id.clone_from(&other.external_id);
        }
        if self.dhash_64.is_none() {
            self.dhash_64 = other.dhash_64;
        }
        if self.phash_64.is_none() {
            self.phash_64 = other.phash_64;
        }
    }

    /// Parses and sets `capture_time_utc` from an EXIF or ISO-8601 timestamp string if currently `None`.
    pub fn set_capture_time_str(&mut self, raw: &str) {
        if self.capture_time_utc.is_none() {
            self.capture_time_utc = parse_timestamp_utc_ms(raw);
        }
    }

    /// Returns the trimmed, lowercase basename of `original_filename`.
    pub fn normalized_filename(&self) -> Option<String> {
        let raw = self.original_filename.as_deref()?.trim();
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
        (!base.is_empty()).then(|| base.to_ascii_lowercase())
    }

    /// Returns the trimmed, lowercase file stem (without extension) of `original_filename`.
    pub fn normalized_stem(&self) -> Option<String> {
        let name = self.normalized_filename()?;
        let stem = match name.rsplit_once('.') {
            Some((s, _)) if !s.is_empty() => s,
            _ => name.as_str(),
        };
        Some(stem.to_owned())
    }

    /// Returns trimmed, lowercase `camera_model`.
    pub fn normalized_camera_model(&self) -> Option<String> {
        let m = self.camera_model.as_deref()?.trim();
        (!m.is_empty()).then(|| m.to_ascii_lowercase())
    }

    /// Returns `true` if either `dhash_64` or `phash_64` is populated.
    pub const fn has_perceptual_hash(&self) -> bool {
        self.dhash_64.is_some() || self.phash_64.is_some()
    }
}

/// Bitwise Hamming distance between two 64-bit perceptual hashes (`0..=64`).
#[inline]
pub const fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Area-average downsamples (or nearest-center upsamples) a `sw x sh` plane into `dw x dh`
/// using a caller-supplied pixel luminance closure (zero heap allocation).
fn downsample_luma_fn(
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    out: &mut [f64],
    luma_at: impl Fn(usize) -> f64,
) {
    for dy in 0..dh {
        let y0 = (dy * sh) / dh;
        let y1 = (((dy + 1) * sh).div_ceil(dh)).clamp(y0 + 1, sh);
        for dx in 0..dw {
            let x0 = (dx * sw) / dw;
            let x1 = (((dx + 1) * sw).div_ceil(dw)).clamp(x0 + 1, sw);
            let mut sum = 0.0f64;
            for y in y0..y1 {
                let row_start = y * sw;
                for x in x0..x1 {
                    sum += luma_at(row_start + x);
                }
            }
            let cnt = ((y1 - y0) * (x1 - x0)) as f64;
            out[dy * dw + dx] = sum / cnt;
        }
    }
}

fn dhash_from_grid(grid: &[f64; 9 * 8]) -> u64 {
    let mut hash = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            let a = grid[y * 9 + x];
            let b = grid[y * 9 + x + 1];
            let eps = 1e-12 * a.abs().max(b.abs()).max(1.0);
            if a > b + eps {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash
}

fn phash_from_grid(grid: &[f64; 32 * 32]) -> u64 {
    const N: usize = 32;
    const K: usize = 8;

    let mut cos_tbl = [[0.0f64; N]; K];
    for (u, row) in cos_tbl.iter_mut().enumerate() {
        let factor = std::f64::consts::PI * (u as f64) / ((2 * N) as f64);
        for (x, slot) in row.iter_mut().enumerate() {
            *slot = (((2 * x + 1) as f64) * factor).cos();
        }
    }

    let mut row_dct = [[0.0f64; K]; N];
    for y in 0..N {
        let src = &grid[y * N..(y + 1) * N];
        for u in 0..K {
            let c = &cos_tbl[u];
            let mut acc = 0.0f64;
            for x in 0..N {
                acc += src[x] * c[x];
            }
            row_dct[y][u] = acc;
        }
    }

    let mut dct = [0.0f64; K * K];
    for v in 0..K {
        let cv = &cos_tbl[v];
        for u in 0..K {
            let mut acc = 0.0f64;
            for y in 0..N {
                acc += row_dct[y][u] * cv[y];
            }
            dct[v * K + u] = acc;
        }
    }

    let mut ac = [0.0f64; 63];
    ac.copy_from_slice(&dct[1..64]);
    ac.sort_unstable_by(f64::total_cmp);
    let median = ac[31];
    if ac[62] - ac[0] <= 1e-9 * dct[0].abs().max(1.0) {
        return 0;
    }

    let mut hash = 0u64;
    for (i, &val) in dct.iter().enumerate().skip(1) {
        if val > median {
            hash |= 1u64 << i;
        }
    }
    hash
}

/// Computes a deterministic 64-bit horizontal difference hash (`dHash`) from a `width x height`
/// row-major luminance plane (`9x8` area-averaged luma).
pub fn compute_dhash_luma(luma: &[f32], width: usize, height: usize) -> Option<u64> {
    let expected = width.checked_mul(height)?;
    if width == 0 || height == 0 || luma.len() != expected {
        return None;
    }
    let mut grid = [0.0f64; 9 * 8];
    downsample_luma_fn(width, height, 9, 8, &mut grid, |i| {
        let v = luma[i];
        if v.is_finite() { f64::from(v) } else { 0.0 }
    });
    Some(dhash_from_grid(&grid))
}

/// Computes a deterministic 64-bit DCT perceptual hash (`pHash`) from a `width x height`
/// row-major luminance plane (`32x32` area-averaged luma, top-left `8x8` DCT-II AC median).
pub fn compute_phash_luma(luma: &[f32], width: usize, height: usize) -> Option<u64> {
    let expected = width.checked_mul(height)?;
    if width == 0 || height == 0 || luma.len() != expected {
        return None;
    }
    let mut grid = [0.0f64; 32 * 32];
    downsample_luma_fn(width, height, 32, 32, &mut grid, |i| {
        let v = luma[i];
        if v.is_finite() { f64::from(v) } else { 0.0 }
    });
    Some(phash_from_grid(&grid))
}

fn srgb_u8_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut tbl = [0.0f32; 256];
        for (i, slot) in tbl.iter_mut().enumerate() {
            let x = (i as f32) / 255.0;
            *slot = if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            };
        }
        tbl
    })
}

#[inline]
fn srgb_u8_to_linear(v: u8) -> f32 {
    srgb_u8_lut()[usize::from(v)]
}

#[inline]
fn srgb_u16_to_linear(v: u16) -> f32 {
    let x = f32::from(v) / 65535.0;
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

fn hashes_from_luma_fn(width: usize, height: usize, luma_at: impl Fn(usize) -> f64) -> (u64, u64) {
    let mut d_grid = [0.0f64; 9 * 8];
    downsample_luma_fn(width, height, 9, 8, &mut d_grid, &luma_at);
    let mut p_grid = [0.0f64; 32 * 32];
    downsample_luma_fn(width, height, 32, 32, &mut p_grid, &luma_at);
    (dhash_from_grid(&d_grid), phash_from_grid(&p_grid))
}

/// Computes `(dhash_64, phash_64)` from packed 8-bit sRGB `[R, G, B]` pixels.
pub fn compute_perceptual_hashes_rgb8(
    rgb: &[u8],
    width: usize,
    height: usize,
) -> Option<(u64, u64)> {
    let npx = width.checked_mul(height)?;
    let expected = npx.checked_mul(3)?;
    if width == 0 || height == 0 || rgb.len() != expected {
        return None;
    }
    let lut = srgb_u8_lut();
    Some(hashes_from_luma_fn(width, height, |i| {
        let off = i * 3;
        let r = lut[usize::from(rgb[off])];
        let g = lut[usize::from(rgb[off + 1])];
        let b = lut[usize::from(rgb[off + 2])];
        f64::from(0.2126 * r + 0.7152 * g + 0.0722 * b)
    }))
}

/// Computes `(dhash_64, phash_64)` from packed 8-bit sRGB `[R, G, B, A]` pixels.
pub fn compute_perceptual_hashes_rgba8(
    rgba: &[u8],
    width: usize,
    height: usize,
) -> Option<(u64, u64)> {
    let npx = width.checked_mul(height)?;
    let expected = npx.checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return None;
    }
    let lut = srgb_u8_lut();
    Some(hashes_from_luma_fn(width, height, |i| {
        let off = i * 4;
        let r = lut[usize::from(rgba[off])];
        let g = lut[usize::from(rgba[off + 1])];
        let b = lut[usize::from(rgba[off + 2])];
        f64::from(0.2126 * r + 0.7152 * g + 0.0722 * b)
    }))
}

/// Computes `(dhash_64, phash_64)` from packed 8-bit grayscale sRGB pixels.
pub fn compute_perceptual_hashes_luma8(
    luma_u8: &[u8],
    width: usize,
    height: usize,
) -> Option<(u64, u64)> {
    let npx = width.checked_mul(height)?;
    if width == 0 || height == 0 || luma_u8.len() != npx {
        return None;
    }
    Some(hashes_from_luma_fn(width, height, |i| {
        f64::from(srgb_u8_to_linear(luma_u8[i]))
    }))
}

/// Computes `(dhash_64, phash_64)` from packed 16-bit sRGB `[R, G, B]` pixels.
pub fn compute_perceptual_hashes_rgb16(
    rgb: &[u16],
    width: usize,
    height: usize,
) -> Option<(u64, u64)> {
    let npx = width.checked_mul(height)?;
    let expected = npx.checked_mul(3)?;
    if width == 0 || height == 0 || rgb.len() != expected {
        return None;
    }
    Some(hashes_from_luma_fn(width, height, |i| {
        let off = i * 3;
        let r = srgb_u16_to_linear(rgb[off]);
        let g = srgb_u16_to_linear(rgb[off + 1]);
        let b = srgb_u16_to_linear(rgb[off + 2]);
        f64::from(0.2126 * r + 0.7152 * g + 0.0722 * b)
    }))
}

/// Computes `(dhash_64, phash_64)` from packed 16-bit sRGB `[R, G, B, A]` pixels.
pub fn compute_perceptual_hashes_rgba16(
    rgba: &[u16],
    width: usize,
    height: usize,
) -> Option<(u64, u64)> {
    let npx = width.checked_mul(height)?;
    let expected = npx.checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return None;
    }
    Some(hashes_from_luma_fn(width, height, |i| {
        let off = i * 4;
        let r = srgb_u16_to_linear(rgba[off]);
        let g = srgb_u16_to_linear(rgba[off + 1]);
        let b = srgb_u16_to_linear(rgba[off + 2]);
        f64::from(0.2126 * r + 0.7152 * g + 0.0722 * b)
    }))
}

/// Computes `(dhash_64, phash_64)` from packed 16-bit grayscale sRGB pixels.
pub fn compute_perceptual_hashes_luma16(
    luma_u16: &[u16],
    width: usize,
    height: usize,
) -> Option<(u64, u64)> {
    let npx = width.checked_mul(height)?;
    if width == 0 || height == 0 || luma_u16.len() != npx {
        return None;
    }
    Some(hashes_from_luma_fn(width, height, |i| {
        f64::from(srgb_u16_to_linear(luma_u16[i]))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perceptual_hashes_are_deterministic_and_brightness_invariant() {
        let w = 64usize;
        let h = 48usize;
        let mut img_a = vec![0u8; w * h * 3];
        let mut img_b = vec![0u8; w * h * 3];
        let mut img_c = vec![0u8; w * h * 3];

        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                let base = (((x * 4) + (y * 2)) % 200) as u8;
                let shifted = base.saturating_add(35);
                let inv = 255u8.saturating_sub(base);
                img_a[idx] = base;
                img_a[idx + 1] = base.saturating_mul(2) / 3;
                img_a[idx + 2] = base / 2;

                img_b[idx] = shifted;
                img_b[idx + 1] = shifted.saturating_mul(2) / 3;
                img_b[idx + 2] = shifted / 2;

                img_c[idx] = inv;
                img_c[idx + 1] = (255 - base) / 2;
                img_c[idx + 2] = base;
            }
        }

        let (da, pa) = compute_perceptual_hashes_rgb8(&img_a, w, h).unwrap();
        let (db, pb) = compute_perceptual_hashes_rgb8(&img_b, w, h).unwrap();
        let (dc, pc) = compute_perceptual_hashes_rgb8(&img_c, w, h).unwrap();

        assert_ne!(da, 0);
        assert_ne!(pa, 0);
        assert!(
            hamming_distance(da, db) <= 4,
            "dhash dist {}",
            hamming_distance(da, db)
        );
        assert!(
            hamming_distance(pa, pb) <= 4,
            "phash dist {}",
            hamming_distance(pa, pb)
        );
        assert!(hamming_distance(da, dc) >= 20);
        assert!(hamming_distance(pa, pc) >= 20);

        let flat = vec![128u8; w * h * 3];
        let (df, pf) = compute_perceptual_hashes_rgb8(&flat, w, h).unwrap();
        assert_eq!(df, 0);
        assert_eq!(pf, 0);
    }

    #[test]
    fn location_role_parses_and_reports_tier() {
        assert_eq!(
            "original".parse::<LocationRole>().unwrap(),
            LocationRole::Original
        );
        assert_eq!(
            "backup-copy".parse::<LocationRole>().unwrap(),
            LocationRole::BackupCopy
        );
        assert_eq!(
            "smart_preview".parse::<LocationRole>().unwrap(),
            LocationRole::SmartPreview
        );
        assert_eq!(
            "preview-cache".parse::<LocationRole>().unwrap(),
            LocationRole::PreviewCache
        );
        assert!(LocationRole::Original.is_original_tier());
        assert!(LocationRole::BackupCopy.is_original_tier());
        assert!(!LocationRole::SmartPreview.is_original_tier());
        assert!(LocationRole::PreviewCache.is_preview_tier());
    }

    #[test]
    fn capture_fingerprint_validation_and_helpers() {
        let mut fp = CaptureFingerprint {
            original_filename: Some("  /DCIM/100EOS5D/IMG_0042.CR3 ".to_owned()),
            camera_model: Some(" Canon EOS R5 ".to_owned()),
            ..CaptureFingerprint::default()
        };
        fp.set_capture_time_str("2026:07:14 10:30:00");
        fp.validate().unwrap();
        assert_eq!(fp.normalized_filename().as_deref(), Some("img_0042.cr3"));
        assert_eq!(fp.normalized_stem().as_deref(), Some("img_0042"));
        assert_eq!(
            fp.normalized_camera_model().as_deref(),
            Some("canon eos r5")
        );
        assert!(fp.capture_time_utc.is_some());

        let other = CaptureFingerprint {
            original_filename: Some("IGNORED.JPG".to_owned()),
            camera_make: Some("Canon".to_owned()),
            dhash_64: Some(0x1234),
            phash_64: Some(0x5678),
            ..CaptureFingerprint::default()
        };
        fp.merge_missing(&other);
        assert_eq!(
            fp.original_filename.as_deref(),
            Some("  /DCIM/100EOS5D/IMG_0042.CR3 ")
        );
        assert_eq!(fp.camera_make.as_deref(), Some("Canon"));
        assert!(fp.has_perceptual_hash());

        let bad = CaptureFingerprint {
            camera_model: Some("bad\nmodel".to_owned()),
            ..CaptureFingerprint::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn perceptual_hashes_agree_across_rgb_rgba_luma_and_u16() {
        let w = 40usize;
        let h = 32usize;
        let mut rgb8 = Vec::with_capacity(w * h * 3);
        let mut rgba8 = Vec::with_capacity(w * h * 4);
        let mut rgb16 = Vec::with_capacity(w * h * 3);
        let mut rgba16 = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let v = (((x * 7) + (y * 5)) % 256) as u8;
                rgb8.extend_from_slice(&[v, v, v]);
                rgba8.extend_from_slice(&[v, v, v, 255]);
                let v16 = u16::from(v) * 257;
                rgb16.extend_from_slice(&[v16, v16, v16]);
                rgba16.extend_from_slice(&[v16, v16, v16, 65535]);
            }
        }
        let h_rgb8 = compute_perceptual_hashes_rgb8(&rgb8, w, h).unwrap();
        let h_rgba8 = compute_perceptual_hashes_rgba8(&rgba8, w, h).unwrap();
        let h_rgb16 = compute_perceptual_hashes_rgb16(&rgb16, w, h).unwrap();
        let h_rgba16 = compute_perceptual_hashes_rgba16(&rgba16, w, h).unwrap();
        assert_eq!(h_rgb8, h_rgba8);
        assert_eq!(h_rgb8, h_rgb16);
        assert_eq!(h_rgb8, h_rgba16);
        assert!(compute_perceptual_hashes_luma8(&[0u8; 4], 2, 3).is_none());
        assert!(compute_perceptual_hashes_luma16(&[0u16; 4], 2, 3).is_none());
    }
}
