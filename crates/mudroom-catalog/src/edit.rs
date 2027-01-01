//! Non-destructive bulk edit batch engine, `EditPatch` algebra, `libimg-raw`/`libimg-ops`
//! pipeline integration, `LookProfile`/`StyleProfile` matching, bounded `rayon` + `tokio`
//! execution (`FgGuard` + `ResourceBudget`), and atomic CRDT `batch_id` / `undo-batch`
//! (`specs/edit.md` §2–5).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use libimg_codec::{
    CodecFormat, DecodedImage, decode_auto, decode_format, decode_jpeg, decode_png,
    encode_format_with_policy_and_xmp,
};
use libimg_core::{
    DecodeCapabilities, ImageSpec, MetadataPolicy, Orientation, PixelFormat, ResourceBudget,
    SampleType,
};
use libimg_io::MemorySource;
use libimg_ops::{
    AdaptiveApplyMode, AlignedImagePair, ContactSheetCellMode, ContactSheetItem, ContactSheetSpec,
    CubeLut, EditDelta as LibimgEditDelta, GeometryTransform, LookProfile, LutColorSpace,
    SolveResult, SolveStatus, StyleApplyOptions, TemporalSmoothOptions, apply_crop_rgba_f32,
    apply_cube_lut_rgba_f32, apply_edit_delta_rgba_f32, apply_geometry_rgba_f32,
    color::{linear_to_srgb_span_inplace, srgb_to_linear_span_inplace},
    compose_contact_sheet, compute_auto_crop, extract_look_profile, fit_look_from_pairs,
    geometry::{CropRect as LibimgCropRect, CropSpec},
    smooth_edit_deltas, solve_look_profile, solve_look_profile_with_lut,
};
use libimg_raw::{
    DevelopParams, HighlightRecoveryParams, StyleProfile, decode_and_develop_dng,
    decode_camera_raw, develop_raw_pixels, extract_raw_preview, looks_like_camera_raw,
    looks_like_dng,
};
use libimg_store::IdleSyncPolicy;
use mudroom_core::{AssetId, ResourcePreset, WorkspaceDocKey, parse_query, parse_timestamp_utc_ms};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::{
    crdt::{
        CatalogEvent, CatalogOp, CatalogState, HlcClock, HlcTimestamp, TypedTagProvenanceAction,
    },
    error::{CatalogError, Result},
    model::{
        Asset, AssetKey, BatchId, BatchMeta, BatchPriorAssetField, BatchPriorCollection,
        BatchPriorVariant, BatchPriorWorkspaceDoc, CollectionId, CollectionKind, CropRect,
        CurvePoint, EditDelta, Flag, PriorAssetFieldValue, PriorCollectionState, ProposalId,
        Rating, SmartPredicate, TagProvenance, Variant, VariantId, VariantRef,
    },
    proposal::TargetRegisterKey,
};

/// Schema identifier for [`EditPlan`] JSON payloads.
pub const EDIT_PLAN_SCHEMA: &str = "mudroom.edit_plan@v1";
/// Schema identifier for [`BatchEditReport`] JSON payloads.
pub const BATCH_EDIT_REPORT_SCHEMA: &str = "mudroom.batch_edit_report@v1";
/// Schema identifier for [`BatchProgressEvent`] NDJSON streaming lines.
pub const BATCH_PROGRESS_SCHEMA: &str = "mudroom.batch_progress@v1";

/// Optional non-scalar field patch (`Set` or `Clear`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum PatchValue<T> {
    /// Replace field with `value`.
    Set(T),
    /// Clear field back to `None` / empty.
    Clear,
}

/// Scalar field adjustment (`Set`, relative `Add`, multiplicative `Scale`, or `Clear`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum ScalarOp {
    /// Absolute assignment (`--ev +0.5`).
    Set(f64),
    /// Relative delta from current effective value (`--ev-rel +0.3`).
    Add(f64),
    /// Multiplicative scale around neutral (`--wb-temp-scale 1.05`).
    Scale(f64),
    /// Reset field back to `None` / neutral.
    Clear,
}

/// Content-aware automatic estimator invoked before manual [`ScalarOp`] trims.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AutoOp {
    /// Percentile tonal balancing (`--auto-level`).
    AutoLevel {
        /// Maximum target highlight clipping percentage (default `0.5`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_clip_pct: Option<f64>,
    },
    /// Gray-world / neutral-anchor white balance (`--auto-wb`).
    AutoWb,
    /// Straighten horizon angle clamped within `max_deg` (`--auto-horizon`).
    AutoHorizon {
        /// Maximum absolute auto-straighten degrees (default `15.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_deg: Option<f64>,
    },
    /// Inscribed auto-crop preserving aspect ratio (`--auto-crop`).
    AutoCrop {
        /// Optional `(w, h)` target aspect ratio.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aspect: Option<(u32, u32)>,
    },
}

/// Reference to a persisted 6-stage `StyleProfile` (`EditDelta.extra["mudroom.style_v1"]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StyleProfileRef {
    /// Profile identifier.
    pub profile_id: String,
    /// Optional content BLAKE3 hex digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    /// Apply mode (`"static"`, `"highlights-only"`, `"scene-adaptive"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive_mode: Option<String>,
    /// Blend strength in `0.0..=1.0`.
    pub strength: f64,
}

/// Reference to a `.cube` 1D/3D LUT (`EditDelta.extra["mudroom.lut_v1"]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LutRef {
    /// Optional BLAKE3 hex digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    /// Optional filesystem path hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_hint: Option<String>,
    /// Blend intensity in `0.0..=1.0`.
    pub intensity: f64,
}

/// Detail parameters stored in `EditDelta.extra["mudroom.detail_v1"]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DetailPatch {
    /// Sharpening amount (`0.0..=2.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharpen_amount: Option<f64>,
    /// Sharpening radius (`0.3..=5.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharpen_radius: Option<f64>,
    /// Film grain amount (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grain_amount: Option<f64>,
}

/// Color-grading parameters stored in `EditDelta.extra["mudroom.color_v1"]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColorPatch {
    /// Selective HSL / OKLCH JSON payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_tone: Option<serde_json::Value>,
}

/// Extended geometry parameters stored in `EditDelta.extra["mudroom.geometry_v1"]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GeometryPatch {
    /// Radial distortion coefficient `k1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k1: Option<f64>,
    /// Radial distortion coefficient `k2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k2: Option<f64>,
    /// Horizontal keystone tilt in degrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keystone_h: Option<f64>,
    /// Vertical keystone tilt in degrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keystone_v: Option<f64>,
    /// Enable inscribed auto-crop after rotation/keystone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_crop: Option<bool>,
}

/// Zero-I/O composable patch over [`EditDelta`] supporting both absolute and relative bulk ops.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EditPatch {
    /// Exposure compensation (`ev_delta`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ev: Option<ScalarOp>,
    /// White balance temperature (`wb_temp_k`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wb_temp_k: Option<ScalarOp>,
    /// White balance green-magenta tint (`wb_tint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wb_tint: Option<ScalarOp>,
    /// Midtone contrast (`contrast`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contrast: Option<ScalarOp>,
    /// Highlight recovery/boost (`highlights`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlights: Option<ScalarOp>,
    /// Shadow lift/deepen (`shadows`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadows: Option<ScalarOp>,
    /// White point (`whites`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whites: Option<ScalarOp>,
    /// Black point (`blacks`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blacks: Option<ScalarOp>,
    /// Micro-contrast clarity (`clarity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clarity: Option<ScalarOp>,
    /// Selective muted-color vibrance (`vibrance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vibrance: Option<ScalarOp>,
    /// Global saturation (`saturation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saturation: Option<ScalarOp>,
    /// Straightening rotation (`rotation_deg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_deg: Option<ScalarOp>,
    /// Crop rectangle (`crop`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<PatchValue<CropRect>>,
    /// 1D parametric tone curve (`tone_curve`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone_curve: Option<PatchValue<Vec<CurvePoint>>>,
    /// Creative LookProfile identifier (`Variant::look_profile_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look_profile_id: Option<PatchValue<String>>,
    /// StyleProfile reference stored in `extra["mudroom.style_v1"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_profile_ref: Option<PatchValue<StyleProfileRef>>,
    /// Cube LUT reference stored in `extra["mudroom.lut_v1"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lut_ref: Option<PatchValue<LutRef>>,
    /// Detail patch stored in `extra["mudroom.detail_v1"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<DetailPatch>,
    /// Color patch stored in `extra["mudroom.color_v1"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<ColorPatch>,
    /// Geometry patch stored in `extra["mudroom.geometry_v1"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<GeometryPatch>,
    /// Automatic estimators evaluated before manual trims.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_ops: Vec<AutoOp>,
}

/// Decoded linear sRGB `RGBA_F32` image buffer ready for pure-image `libimg-ops` evaluation.
#[derive(Debug, Clone)]
pub struct DecodedLinearFrame {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Interleaved linear sRGB `RGBA_F32` pixels (`width * height`).
    pub rgba_f32: Vec<[f32; 4]>,
    /// Optional source EXIF orientation.
    pub orientation: Option<Orientation>,
    /// Optional raw TIFF-header EXIF payload.
    pub exif: Option<std::sync::Arc<[u8]>>,
}

impl DecodedLinearFrame {
    /// Constructs a validated [`DecodedLinearFrame`].
    pub fn new(width: u32, height: u32, rgba_f32: Vec<[f32; 4]>) -> Result<Self> {
        let expected = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .ok_or_else(|| CatalogError::invalid_field("frame_dims", "dimensions overflow"))?;
        if width == 0 || height == 0 || rgba_f32.len() != expected {
            return Err(CatalogError::invalid_field(
                "frame",
                format!(
                    "expected {expected} pixels for {width}x{height}, got {}",
                    rgba_f32.len()
                ),
            ));
        }
        Ok(Self {
            width,
            height,
            rgba_f32,
            orientation: None,
            exif: None,
        })
    }

    /// Converts linear sRGB `RGBA_F32` into an sRGB-encoded `RGBA8` [`DecodedImage`].
    pub fn to_decoded_srgb_rgba8(&self) -> Result<DecodedImage> {
        let mut srgb = self.rgba_f32.clone();
        linear_to_srgb_span_inplace(&mut srgb);
        let mut bytes = Vec::with_capacity(srgb.len() * 4);
        for px in srgb {
            for c in px {
                let u = (c.clamp(0.0, 1.0) * 255.0 + 0.5).floor() as u8;
                bytes.push(u);
            }
        }
        let mut spec = ImageSpec::new(self.width, self.height, PixelFormat::RGBA8)
            .map_err(|e| CatalogError::Io(format!("build ImageSpec: {e}")))?;
        spec.orientation = self.orientation;
        spec.exif = self.exif.clone();
        DecodedImage::new(spec, DecodeCapabilities::default(), bytes)
            .map_err(|e| CatalogError::Io(format!("build DecodedImage: {e}")))
    }
}

/// Output raster format for [`encode_linear_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportImageFormat {
    /// Baseline JPEG (`quality: 1..=100`).
    Jpeg {
        /// Quality `1..=100`.
        quality: u8,
    },
    /// Lossless PNG.
    Png,
    /// Lossless TIFF.
    Tiff,
}

impl Default for ExportImageFormat {
    fn default() -> Self {
        Self::Jpeg { quality: 92 }
    }
}

impl ExportImageFormat {
    /// Maps to [`CodecFormat`].
    pub fn codec_format(self) -> CodecFormat {
        match self {
            Self::Jpeg { .. } => CodecFormat::Jpeg,
            Self::Png => CodecFormat::Png,
            Self::Tiff => CodecFormat::Tiff,
        }
    }

    /// Preferred file extension without dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg { .. } => "jpg",
            Self::Png => "png",
            Self::Tiff => "tif",
        }
    }
}

/// Decodes a local image or camera RAW file into linear sRGB `RGBA_F32`.
pub fn decode_path_to_linear(
    path: &Path,
    budget: &ResourceBudget,
    proxy_only: bool,
) -> Result<DecodedLinearFrame> {
    let bytes = std::fs::read(path)?;
    decode_bytes_to_linear(
        &bytes,
        path.extension().and_then(|s| s.to_str()),
        budget,
        proxy_only,
    )
}

/// Decodes raw file bytes (camera RAW, DNG, JPEG, PNG, TIFF, etc.) into linear sRGB `RGBA_F32`.
pub fn decode_bytes_to_linear(
    bytes: &[u8],
    ext_hint: Option<&str>,
    budget: &ResourceBudget,
    proxy_only: bool,
) -> Result<DecodedLinearFrame> {
    let is_dng = looks_like_dng(bytes) || ext_hint.is_some_and(|e| e.eq_ignore_ascii_case("dng"));
    let is_raw = !is_dng
        && (looks_like_camera_raw(bytes)
            || ext_hint.is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "cr2" | "cr3" | "nef" | "arw" | "orf" | "rw2" | "raf" | "pef" | "srw" | "raw"
                )
            }));

    if (is_dng || is_raw) && proxy_only {
        let src = MemorySource::new(bytes);
        if let Ok(Some(prev)) = extract_raw_preview(&src, budget)
            && let Ok(img) = decode_jpeg(&prev.bytes, budget)
        {
            return decoded_image_to_linear(&img);
        }
    }

    if is_dng {
        let (spec, caps, raw_bytes) = decode_and_develop_dng(bytes, None, budget, false)
            .map_err(|e| CatalogError::Io(format!("decode DNG: {e}")))?;
        let img = DecodedImage::new(spec, caps, raw_bytes)
            .map_err(|e| CatalogError::Io(format!("wrap DNG DecodedImage: {e}")))?;
        return decoded_image_to_linear(&img);
    }

    if is_raw {
        let raw = decode_camera_raw(bytes, budget)
            .map_err(|e| CatalogError::Io(format!("decode camera RAW: {e}")))?;
        let params = DevelopParams::from_camera_raw_metadata(&raw.metadata, None)
            .map_err(|e| CatalogError::Io(format!("RAW develop params: {e}")))?;
        let rgba_f32 = develop_raw_pixels(&raw.mosaic, &params, budget)
            .map_err(|e| CatalogError::Io(format!("develop RAW pixels: {e}")))?;
        return DecodedLinearFrame {
            width: raw.mosaic.width(),
            height: raw.mosaic.height(),
            rgba_f32,
            orientation: None,
            exif: None,
        }
        .validate_non_empty();
    }

    let img = decode_auto(bytes, budget)
        .map(|(_, img)| img)
        .or_else(|_| decode_by_ext(bytes, ext_hint, budget))
        .map_err(|e| CatalogError::Io(format!("decode image: {e}")))?;

    decoded_image_to_linear(&img)
}

fn decode_by_ext(
    bytes: &[u8],
    ext_hint: Option<&str>,
    budget: &ResourceBudget,
) -> libimg_core::ImgResult<DecodedImage> {
    if let Some(ext) = ext_hint
        && let Some(fmt) = CodecFormat::from_extension(ext)
    {
        return decode_format(bytes, fmt, budget);
    }
    decode_png(bytes, budget).or_else(|_| decode_jpeg(bytes, budget))
}

fn decoded_image_to_linear(img: &DecodedImage) -> Result<DecodedLinearFrame> {
    let mut rgba_f32 = img
        .to_rgba_f32()
        .map_err(|e| CatalogError::Io(format!("convert DecodedImage to RGBA_F32: {e}")))?;
    if img.spec.format.sample_type != SampleType::F32 {
        srgb_to_linear_span_inplace(&mut rgba_f32);
    }
    Ok(DecodedLinearFrame {
        width: img.width(),
        height: img.height(),
        rgba_f32,
        orientation: img.spec.orientation,
        exif: img.spec.exif.clone(),
    })
}

impl DecodedLinearFrame {
    fn validate_non_empty(self) -> Result<Self> {
        Self::new(self.width, self.height, self.rgba_f32).map(|mut f| {
            f.orientation = self.orientation;
            f.exif = self.exif;
            f
        })
    }
}

/// Encodes a linear frame through `libimg-codec` with `MetadataPolicy` and optional XMP packet.
pub fn encode_linear_frame(
    frame: &DecodedLinearFrame,
    format: ExportImageFormat,
    metadata_policy: MetadataPolicy,
    xmp_bytes: Option<&[u8]>,
    budget: &ResourceBudget,
) -> Result<Vec<u8>> {
    let decoded = frame.to_decoded_srgb_rgba8()?;
    match format {
        ExportImageFormat::Jpeg { quality } => {
            if quality == 0 || quality > 100 {
                return Err(CatalogError::invalid_field(
                    "jpeg.quality",
                    format!("must be in 1..=100, got {quality}"),
                ));
            }
            if xmp_bytes.is_none() || metadata_policy == MetadataPolicy::StripAllExceptColor {
                let rgb_spec = ImageSpec::new(frame.width, frame.height, PixelFormat::RGB8)
                    .map_err(|e| CatalogError::Io(format!("build RGB8 spec: {e}")))?;
                let clean_spec =
                    libimg_codec::apply_metadata_policy(&rgb_spec, metadata_policy, budget)
                        .map_err(|e| CatalogError::Io(format!("apply metadata policy: {e}")))?;
                let mut rgb_bytes = Vec::with_capacity(frame.rgba_f32.len() * 3);
                for px in decoded.data.as_chunks::<4>().0 {
                    rgb_bytes.extend_from_slice(&px[..3]);
                }
                let opts = libimg_codec::jpeg_codec::JpegEncodeOptions {
                    quality,
                    ..Default::default()
                };
                return libimg_codec::jpeg_codec::encode_jpeg_with_budget(
                    &clean_spec,
                    &rgb_bytes,
                    opts,
                    None,
                    budget,
                )
                .map_err(|e| CatalogError::Io(format!("encode JPEG: {e}")));
            }
            if let Some(xmp) = xmp_bytes {
                let scrubbed_xmp = if metadata_policy == MetadataPolicy::KeepAll {
                    Some(xmp.to_vec())
                } else {
                    libimg_core::scrub_xmp(xmp, metadata_policy, budget)
                        .map_err(|e| CatalogError::Io(format!("scrub XMP: {e}")))?
                };
                if scrubbed_xmp
                    .as_deref()
                    .is_none_or(|x| x.len() + 29 + 2 <= u16::MAX as usize)
                {
                    let rgb_spec = ImageSpec::new(frame.width, frame.height, PixelFormat::RGB8)
                        .map_err(|e| CatalogError::Io(format!("build RGB8 spec: {e}")))?;
                    let clean_spec =
                        libimg_codec::apply_metadata_policy(&rgb_spec, metadata_policy, budget)
                            .map_err(|e| CatalogError::Io(format!("apply metadata policy: {e}")))?;
                    let mut rgb_bytes = Vec::with_capacity(frame.rgba_f32.len() * 3);
                    for px in decoded.data.as_chunks::<4>().0 {
                        rgb_bytes.extend_from_slice(&px[..3]);
                    }
                    let opts = libimg_codec::jpeg_codec::JpegEncodeOptions {
                        quality,
                        ..Default::default()
                    };
                    let jpeg = libimg_codec::jpeg_codec::encode_jpeg_with_budget(
                        &clean_spec,
                        &rgb_bytes,
                        opts,
                        None,
                        budget,
                    )
                    .map_err(|e| CatalogError::Io(format!("encode JPEG: {e}")))?;
                    let Some(ref cx) = scrubbed_xmp else {
                        return Ok(jpeg);
                    };
                    if jpeg.starts_with(&[0xFF, 0xD8]) {
                        const XMP_HDR: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
                        let seg_len = (2 + XMP_HDR.len() + cx.len()) as u16;
                        let mut out = Vec::with_capacity(jpeg.len() + 2 + seg_len as usize);
                        out.extend_from_slice(&jpeg[..2]);
                        out.extend_from_slice(&[0xFF, 0xE1]);
                        out.extend_from_slice(&seg_len.to_be_bytes());
                        out.extend_from_slice(XMP_HDR);
                        out.extend_from_slice(cx);
                        out.extend_from_slice(&jpeg[2..]);
                        return Ok(out);
                    }
                }
            }
            encode_format_with_policy_and_xmp(
                &decoded,
                xmp_bytes,
                CodecFormat::Jpeg,
                metadata_policy,
                budget,
            )
            .map_err(|e| CatalogError::Io(format!("encode JPEG with policy: {e}")))
        }
        ExportImageFormat::Png | ExportImageFormat::Tiff => encode_format_with_policy_and_xmp(
            &decoded,
            xmp_bytes,
            format.codec_format(),
            metadata_policy,
            budget,
        )
        .map_err(|e| CatalogError::Io(format!("encode {:?}: {e}", format))),
    }
}

/// Converts a canonical [`EditDelta`] into `libimg_ops::EditDelta`.
pub fn mudroom_delta_to_libimg(delta: &EditDelta) -> LibimgEditDelta {
    let wb_temp_delta = match delta.wb_temp_k {
        Some(v) if (-5000.0..=5000.0).contains(&v) && v < 1800.0 => v as f32,
        Some(v) => (v - 5500.0) as f32,
        None => 0.0,
    };
    let wb_tint_delta = delta.wb_tint.unwrap_or(0.0) as f32;
    let ev_delta = delta.ev_delta.unwrap_or(0.0) as f32;
    let black_lift = (delta.blacks.unwrap_or(0.0) / 100.0) as f32 * 0.15;
    let shadow_lift = (delta.shadows.unwrap_or(0.0) / 100.0) as f32 * 0.25;
    let highlight_protect = (-delta.highlights.unwrap_or(0.0) / 100.0) as f32 * 0.25;
    let contrast_delta = (delta.contrast.unwrap_or(0.0) / 100.0) as f32 * 0.5;
    let chroma_scale = (1.0 + delta.saturation.unwrap_or(0.0) / 100.0).clamp(0.0, 2.0) as f32;

    LibimgEditDelta {
        ev_delta,
        wb_temp_delta,
        wb_tint_delta,
        black_lift,
        shadow_lift,
        highlight_protect,
        contrast_delta,
        chroma_scale,
    }
}

/// Converts a solver [`LibimgEditDelta`] into canonical [`EditDelta`], recording exact
/// solver diagnostics under `EditDelta.extra["mudroom.look_solve_v1"]`.
pub fn libimg_solve_to_mudroom(solve: &SolveResult, as_shot_kelvin: Option<f64>) -> EditDelta {
    let d = &solve.delta;
    let mut out = EditDelta::default();
    if d.ev_delta.abs() > 1e-4 {
        out.ev_delta = Some(f64::from(d.ev_delta));
    }
    if d.wb_temp_delta.abs() > 1e-3 {
        let val = match as_shot_kelvin {
            Some(base) => (base + f64::from(d.wb_temp_delta)).clamp(1800.0, 50000.0),
            None => f64::from(d.wb_temp_delta).clamp(-5000.0, 5000.0),
        };
        out.wb_temp_k = Some(val);
    }
    if d.wb_tint_delta.abs() > 1e-3 {
        out.wb_tint = Some(f64::from(d.wb_tint_delta).clamp(-150.0, 150.0));
    }
    if d.black_lift.abs() > 1e-4 {
        out.blacks = Some((f64::from(d.black_lift) / 0.15 * 100.0).clamp(-100.0, 100.0));
    }
    if d.shadow_lift.abs() > 1e-4 {
        out.shadows = Some((f64::from(d.shadow_lift) / 0.25 * 100.0).clamp(-100.0, 100.0));
    }
    if d.highlight_protect.abs() > 1e-4 {
        out.highlights =
            Some((-f64::from(d.highlight_protect) / 0.25 * 100.0).clamp(-100.0, 100.0));
    }
    if d.contrast_delta.abs() > 1e-4 {
        out.contrast = Some((f64::from(d.contrast_delta) / 0.5 * 100.0).clamp(-100.0, 100.0));
    }
    if (d.chroma_scale - 1.0).abs() > 1e-4 {
        out.saturation = Some(((f64::from(d.chroma_scale) - 1.0) * 100.0).clamp(-100.0, 100.0));
    }
    out.extra.insert(
        "mudroom.look_solve_v1".to_owned(),
        serde_json::json!({
            "solver_delta": solve.delta,
            "residual_l": solve.residual_l,
            "residual_c": solve.residual_c,
            "wb_confidence": solve.wb_confidence,
            "clipped_hl_pct": solve.clipped_hl_pct,
            "status": solve.status,
            "reasons": solve.reasons,
        }),
    );
    out
}

/// Applies a canonical [`EditDelta`] (tone, WB, whites, vibrance, tone curve, optional
/// `StyleProfile`/`CubeLut`, rotation/geometry, and normalized crop) to `frame` in place.
pub fn apply_mudroom_edit_to_frame(
    frame: &mut DecodedLinearFrame,
    delta: &EditDelta,
    creative_lut: Option<&CubeLut>,
    style_profile: Option<(&StyleProfile, Option<&CubeLut>)>,
    budget: &ResourceBudget,
) -> Result<()> {
    delta.validate()?;
    let lib_delta = mudroom_delta_to_libimg(delta);
    apply_edit_delta_rgba_f32(&mut frame.rgba_f32, &lib_delta)
        .map_err(|e| CatalogError::Io(format!("apply_edit_delta_rgba_f32: {e}")))?;

    // Apply whites & vibrance adjustments in linear space.
    let whites_gain = delta
        .whites
        .map(|w| (1.0 + (w / 100.0) * 0.35).clamp(0.5, 1.8) as f32);
    let vib = delta.vibrance.map(|v| (v / 100.0) as f32);
    if whites_gain.is_some() || vib.is_some() || !delta.tone_curve.is_empty() {
        for px in &mut frame.rgba_f32 {
            if let Some(wg) = whites_gain {
                let luma = 0.2126 * px[0] + 0.7152 * px[1] + 0.0722 * px[2];
                let weight = ((luma - 0.5).max(0.0) * 2.0).min(1.0);
                let g = 1.0 + (wg - 1.0) * weight;
                px[0] = (px[0] * g).max(0.0);
                px[1] = (px[1] * g).max(0.0);
                px[2] = (px[2] * g).max(0.0);
            }
            if let Some(v) = vib {
                let max_c = px[0].max(px[1]).max(px[2]);
                let min_c = px[0].min(px[1]).min(px[2]);
                let sat = if max_c > 1e-6 {
                    (max_c - min_c) / max_c
                } else {
                    0.0
                };
                let scale = (1.0 + v * (1.0 - sat)).clamp(0.0, 2.0);
                let luma = 0.2126 * px[0] + 0.7152 * px[1] + 0.0722 * px[2];
                px[0] = (luma + (px[0] - luma) * scale).max(0.0);
                px[1] = (luma + (px[1] - luma) * scale).max(0.0);
                px[2] = (luma + (px[2] - luma) * scale).max(0.0);
            }
            if delta.tone_curve.len() >= 2 {
                px[0] = eval_piecewise_curve(&delta.tone_curve, px[0]);
                px[1] = eval_piecewise_curve(&delta.tone_curve, px[1]);
                px[2] = eval_piecewise_curve(&delta.tone_curve, px[2]);
            }
        }
    }

    if let Some((style, residual_lut)) = style_profile {
        style
            .apply_rgba_f32(
                frame.width,
                frame.height,
                &mut frame.rgba_f32,
                residual_lut,
                &StyleApplyOptions::default(),
                budget,
            )
            .map_err(|e| CatalogError::Io(format!("StyleProfile::apply_rgba_f32: {e}")))?;
    }

    if let Some(lut) = creative_lut {
        let strength = delta
            .extra
            .get("mudroom.lut_v1")
            .and_then(|v| v.get("intensity"))
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0)
            .clamp(0.0, 1.0) as f32;
        let opts = libimg_ops::LutApplyOptions {
            strength,
            color_space: LutColorSpace::LinearSrgb,
            ..Default::default()
        };
        apply_cube_lut_rgba_f32(&mut frame.rgba_f32, lut, opts)
            .map_err(|e| CatalogError::Io(format!("apply_cube_lut_rgba_f32: {e}")))?;
    }

    let rot = delta.rotation_deg.unwrap_or(0.0);
    let geom_v1 = delta.extra.get("mudroom.geometry_v1");
    let has_geom_v1 = geom_v1.is_some();
    if rot.abs() > 1e-4 || has_geom_v1 {
        let auto_crop = geom_v1
            .and_then(|gv| gv.get("auto_crop"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let transform = GeometryTransform {
            rotate_deg: rot,
            auto_crop,
            ..Default::default()
        };
        let out = apply_geometry_rgba_f32(
            frame.width,
            frame.height,
            &frame.rgba_f32,
            &transform,
            budget,
        )
        .map_err(|e| CatalogError::Io(format!("apply_geometry_rgba_f32: {e}")))?;
        frame.width = out.width;
        frame.height = out.height;
        frame.rgba_f32 = out.pixels;
    }

    if let Some(crop) = &delta.crop {
        let cx = ((crop.left * f64::from(frame.width)).round() as u32)
            .min(frame.width.saturating_sub(1));
        let cy = ((crop.top * f64::from(frame.height)).round() as u32)
            .min(frame.height.saturating_sub(1));
        let cw = (((crop.right - crop.left) * f64::from(frame.width)).round() as u32)
            .max(1)
            .min(frame.width.saturating_sub(cx));
        let ch = (((crop.bottom - crop.top) * f64::from(frame.height)).round() as u32)
            .max(1)
            .min(frame.height.saturating_sub(cy));
        let rect = LibimgCropRect {
            x: cx,
            y: cy,
            width: cw,
            height: ch,
        };
        let (out_rect, cropped) = apply_crop_rgba_f32(
            frame.width,
            frame.height,
            &frame.rgba_f32,
            &CropSpec::Pixels(rect),
            budget,
        )
        .map_err(|e| CatalogError::Io(format!("apply_crop_rgba_f32: {e}")))?;
        frame.width = out_rect.width;
        frame.height = out_rect.height;
        frame.rgba_f32 = cropped;
    }

    Ok(())
}

fn eval_piecewise_curve(pts: &[CurvePoint], x: f32) -> f32 {
    let xf = f64::from(x.clamp(0.0, 1.0));
    if xf <= pts[0].x {
        return pts[0].y.clamp(0.0, 1.0) as f32;
    }
    for win in pts.windows(2) {
        if xf <= win[1].x {
            let span = (win[1].x - win[0].x).max(1e-9);
            let t = (xf - win[0].x) / span;
            return (win[0].y + t * (win[1].y - win[0].y)).clamp(0.0, 1.0) as f32;
        }
    }
    pts.last().map_or(x, |p| p.y.clamp(0.0, 1.0) as f32)
}

/// Computes percentile-based `auto_level` exposure, contrast, blacks, and whites adjustments
/// from linear `RGBA_F32` pixel statistics without clipping highlights above `target_clip_pct`.
pub fn auto_level_from_frame(
    frame: &DecodedLinearFrame,
    target_clip_pct: f64,
) -> Result<EditPatch> {
    if frame.rgba_f32.is_empty() {
        return Err(CatalogError::invalid_field("frame", "empty frame"));
    }
    let mut lumas: Vec<f32> = frame
        .rgba_f32
        .iter()
        .map(|px| (0.2126 * px[0] + 0.7152 * px[1] + 0.0722 * px[2]).max(0.0))
        .filter(|l| l.is_finite())
        .collect();
    if lumas.is_empty() {
        return Ok(EditPatch::default());
    }
    lumas.sort_by(f32::total_cmp);
    let pct = |q: f64| -> f64 {
        let idx = (((lumas.len() - 1) as f64) * q).round() as usize;
        f64::from(lumas[idx.min(lumas.len() - 1)])
    };
    let p01 = pct(0.01);
    let p50 = pct(0.50);
    let p_hi = pct((1.0 - (target_clip_pct.clamp(0.01, 20.0) / 100.0)).clamp(0.5, 0.999));

    let desired_mid = 0.18_f64;
    let mut ev_shift = if p50 > 1e-4 {
        (desired_mid / p50).log2().clamp(-2.5, 2.5)
    } else {
        1.0
    };
    if p_hi > 1e-4 {
        let max_safe_ev = (0.95 / p_hi).log2();
        ev_shift = ev_shift.min(max_safe_ev).clamp(-3.0, 3.0);
    }

    let gain = 2.0_f64.powf(ev_shift);
    let scaled_black = p01 * gain;
    let blacks_adj = if scaled_black > 0.03 {
        -((scaled_black - 0.01) * 200.0).clamp(0.0, 45.0)
    } else if scaled_black < 0.002 {
        10.0
    } else {
        0.0
    };
    let spread = (p_hi - p01) * gain;
    let contrast_adj = if spread < 0.45 {
        ((0.55 - spread) * 45.0).clamp(0.0, 35.0)
    } else {
        0.0
    };

    Ok(EditPatch {
        ev: Some(ScalarOp::Set(ev_shift)),
        blacks: (blacks_adj.abs() > 0.1).then_some(ScalarOp::Set(blacks_adj)),
        contrast: (contrast_adj.abs() > 0.1).then_some(ScalarOp::Set(contrast_adj)),
        ..Default::default()
    })
}

/// Computes a gray-world automatic white balance patch (`wb_temp_k`, `wb_tint`).
pub fn auto_wb_from_frame(frame: &DecodedLinearFrame) -> EditPatch {
    let mut sum_r = 0.0_f64;
    let mut sum_g = 0.0_f64;
    let mut sum_b = 0.0_f64;
    let mut count = 0usize;
    for px in &frame.rgba_f32 {
        let l = 0.2126 * px[0] + 0.7152 * px[1] + 0.0722 * px[2];
        if l > 0.02 && l < 0.92 {
            sum_r += f64::from(px[0]);
            sum_g += f64::from(px[1]);
            sum_b += f64::from(px[2]);
            count += 1;
        }
    }
    if count == 0 || sum_r <= 1e-6 || sum_g <= 1e-6 || sum_b <= 1e-6 {
        return EditPatch::default();
    }
    let avg_r = sum_r / count as f64;
    let avg_g = sum_g / count as f64;
    let avg_b = sum_b / count as f64;
    // Neutral target: balance B/R ratio via Kelvin shift and G excess via tint.
    let temp_delta = ((avg_b / avg_r).ln() * 1400.0).clamp(-2000.0, 2000.0);
    let tint_delta = (((avg_r + avg_b) * 0.5 / avg_g).ln() * 45.0).clamp(-50.0, 50.0);
    EditPatch {
        wb_temp_k: Some(ScalarOp::Add(temp_delta)),
        wb_tint: Some(ScalarOp::Add(tint_delta)),
        ..Default::default()
    }
}

/// Result of resolving an [`EditPatch`] against an existing [`EditDelta`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedPatchOutcome {
    /// Resulting clamped [`EditDelta`].
    pub after: EditDelta,
    /// Names of any fields that were clamped to domain bounds.
    pub clamped_fields: Vec<String>,
}

/// Resolves an [`EditPatch`] onto `base`, applying any [`AutoOp`] estimators (using `frame` when
/// available), relative/absolute [`ScalarOp`] arithmetic, and domain clamping.
pub fn resolve_edit_patch(
    base: &EditDelta,
    patch: &EditPatch,
    frame: Option<&DecodedLinearFrame>,
    relative_wb_mode: bool,
) -> Result<ResolvedPatchOutcome> {
    let mut delta = base.clone();
    let mut clamped_fields = Vec::new();

    for auto_op in &patch.auto_ops {
        match auto_op {
            AutoOp::AutoLevel { target_clip_pct } => {
                if let Some(f) = frame {
                    let auto_patch = auto_level_from_frame(f, target_clip_pct.unwrap_or(0.5))?;
                    let res = resolve_edit_patch(&delta, &auto_patch, None, relative_wb_mode)?;
                    delta = res.after;
                    clamped_fields.extend(res.clamped_fields);
                }
            }
            AutoOp::AutoWb => {
                if let Some(f) = frame {
                    let auto_patch = auto_wb_from_frame(f);
                    let res = resolve_edit_patch(&delta, &auto_patch, None, relative_wb_mode)?;
                    delta = res.after;
                    clamped_fields.extend(res.clamped_fields);
                }
            }
            AutoOp::AutoHorizon { max_deg } => {
                let cap = max_deg.unwrap_or(15.0).abs().min(45.0);
                if let Some(rot) = delta.rotation_deg {
                    delta.rotation_deg = Some(rot.clamp(-cap, cap));
                }
            }
            AutoOp::AutoCrop { aspect } => {
                if let Some(f) = frame {
                    let rot = delta.rotation_deg.unwrap_or(0.0);
                    let transform = GeometryTransform {
                        rotate_deg: rot,
                        auto_crop: true,
                        ..Default::default()
                    };
                    if let Ok(rect) =
                        compute_auto_crop(f.width, f.height, &transform, &ResourceBudget::default())
                    {
                        let fw = f64::from(f.width.max(1));
                        let fh = f64::from(f.height.max(1));
                        let mut l = (f64::from(rect.x) / fw).clamp(0.0, 0.99);
                        let mut t = (f64::from(rect.y) / fh).clamp(0.0, 0.99);
                        let mut r = (f64::from(rect.x + rect.width) / fw).clamp(l + 0.01, 1.0);
                        let mut b = (f64::from(rect.y + rect.height) / fh).clamp(t + 0.01, 1.0);
                        if let Some((aw, ah)) = aspect
                            && *aw > 0
                            && *ah > 0
                        {
                            let target_ar = f64::from(*aw) / f64::from(*ah);
                            let cur_w = (r - l) * fw;
                            let cur_h = (b - t) * fh;
                            if cur_w / cur_h > target_ar {
                                let new_w = (cur_h * target_ar) / fw;
                                let mid = (l + r) * 0.5;
                                l = (mid - new_w * 0.5).max(0.0);
                                r = (l + new_w).min(1.0);
                            } else {
                                let new_h = (cur_w / target_ar) / fh;
                                let mid = (t + b) * 0.5;
                                t = (mid - new_h * 0.5).max(0.0);
                                b = (t + new_h).min(1.0);
                            }
                        }
                        delta.crop = Some(CropRect {
                            left: l,
                            top: t,
                            right: r,
                            bottom: b,
                            angle_deg: delta.rotation_deg.unwrap_or(0.0),
                        });
                    }
                }
            }
        }
    }

    let mut apply_scalar = |name: &str,
                            slot: &mut Option<f64>,
                            op: Option<ScalarOp>,
                            neutral: f64,
                            min_v: f64,
                            max_v: f64|
     -> Result<()> {
        let Some(op) = op else {
            return Ok(());
        };
        let raw = match op {
            ScalarOp::Clear => {
                *slot = None;
                return Ok(());
            }
            ScalarOp::Set(v) => v,
            ScalarOp::Add(dv) => slot.unwrap_or(neutral) + dv,
            ScalarOp::Scale(factor) => slot.unwrap_or(neutral) * factor,
        };
        if !raw.is_finite() {
            return Err(CatalogError::invalid_field(name, "must be finite"));
        }
        let clamped = raw.clamp(min_v, max_v);
        if (clamped - raw).abs() > 1e-9 {
            clamped_fields.push(name.to_owned());
        }
        *slot = Some(clamped);
        Ok(())
    };

    apply_scalar("ev_delta", &mut delta.ev_delta, patch.ev, 0.0, -8.0, 8.0)?;
    let (wb_min, wb_max, wb_neutral) = if relative_wb_mode {
        (-5000.0, 5000.0, 0.0)
    } else {
        (1800.0, 50000.0, 5500.0)
    };
    apply_scalar(
        "wb_temp_k",
        &mut delta.wb_temp_k,
        patch.wb_temp_k,
        wb_neutral,
        wb_min,
        wb_max,
    )?;
    apply_scalar(
        "wb_tint",
        &mut delta.wb_tint,
        patch.wb_tint,
        0.0,
        -150.0,
        150.0,
    )?;
    apply_scalar(
        "contrast",
        &mut delta.contrast,
        patch.contrast,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "highlights",
        &mut delta.highlights,
        patch.highlights,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "shadows",
        &mut delta.shadows,
        patch.shadows,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "whites",
        &mut delta.whites,
        patch.whites,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "blacks",
        &mut delta.blacks,
        patch.blacks,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "clarity",
        &mut delta.clarity,
        patch.clarity,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "vibrance",
        &mut delta.vibrance,
        patch.vibrance,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "saturation",
        &mut delta.saturation,
        patch.saturation,
        0.0,
        -100.0,
        100.0,
    )?;
    apply_scalar(
        "rotation_deg",
        &mut delta.rotation_deg,
        patch.rotation_deg,
        0.0,
        -45.0,
        45.0,
    )?;

    if let Some(ref c) = patch.crop {
        match c {
            PatchValue::Set(rect) => {
                rect.validate()?;
                delta.crop = Some(*rect);
            }
            PatchValue::Clear => {
                delta.crop = None;
            }
        }
    }
    if let Some(ref tc) = patch.tone_curve {
        match tc {
            PatchValue::Set(pts) => {
                for p in pts {
                    p.validate()?;
                }
                delta.tone_curve = pts.clone();
            }
            PatchValue::Clear => {
                delta.tone_curve.clear();
            }
        }
    }
    if let Some(ref sp) = patch.style_profile_ref {
        match sp {
            PatchValue::Set(v) => {
                delta
                    .extra
                    .insert("mudroom.style_v1".to_owned(), serde_json::to_value(v)?);
            }
            PatchValue::Clear => {
                delta.extra.remove("mudroom.style_v1");
            }
        }
    }
    if let Some(ref lr) = patch.lut_ref {
        match lr {
            PatchValue::Set(v) => {
                delta
                    .extra
                    .insert("mudroom.lut_v1".to_owned(), serde_json::to_value(v)?);
            }
            PatchValue::Clear => {
                delta.extra.remove("mudroom.lut_v1");
            }
        }
    }
    if let Some(ref dp) = patch.detail {
        delta
            .extra
            .insert("mudroom.detail_v1".to_owned(), serde_json::to_value(dp)?);
    }
    if let Some(ref cp) = patch.color {
        delta
            .extra
            .insert("mudroom.color_v1".to_owned(), serde_json::to_value(cp)?);
    }
    if let Some(ref gp) = patch.geometry {
        delta
            .extra
            .insert("mudroom.geometry_v1".to_owned(), serde_json::to_value(gp)?);
    }

    delta.validate()?;
    Ok(ResolvedPatchOutcome {
        after: delta,
        clamped_fields,
    })
}

/// Summary of a scene/burst cluster produced by [`cluster_targets`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditClusterSummary {
    /// Deterministic cluster ID (`"cl_01"`, ...).
    pub cluster_id: String,
    /// Number of assets/variants in this cluster.
    pub count: usize,
    /// Earliest capture timestamp in the cluster if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    /// Camera model if uniform/present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
}

/// Per-target entry in [`EditPlan`] and [`BatchEditReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditPlanItem {
    /// Content-addressed asset ID.
    pub asset_id: AssetId,
    /// Target variant ID.
    pub variant_id: VariantId,
    /// Cluster identifier.
    pub cluster_id: String,
    /// Solve classification (`"matched"`, `"clamped"`, `"outlier"`, or `"applied"`).
    pub solve_status: String,
    /// Whether this edit changes the variant relative to `before`.
    pub changed: bool,
    /// Pre-edit [`EditDelta`].
    pub before: EditDelta,
    /// Planned post-edit [`EditDelta`].
    pub after: EditDelta,
    /// Optional `LookProfile` ID update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look_profile_id: Option<String>,
    /// Whether this item creates a new virtual copy (`--fork-from`).
    #[serde(default)]
    pub creates_variant: bool,
    /// Virtual copy label if created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant_name: Option<String>,
    /// Clamped field names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clamped_fields: Vec<String>,
    /// Outlier or diagnostic reasons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

/// Summary counts on [`EditPlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditPlanSummary {
    /// Number of targets that will mutate.
    pub would_update: usize,
    /// Number of targets unchanged.
    pub unchanged: usize,
    /// Number of targets with clamped parameters.
    pub predicted_clamped: usize,
    /// Number of targets flagged as outliers.
    pub predicted_outliers: usize,
}

/// Structured dry-run / preflight edit plan (`mudroom.edit_plan@v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditPlan {
    /// Schema tag (`"mudroom.edit_plan@v1"`).
    pub schema: String,
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Command invocation string.
    pub command: String,
    /// Whether dry-run mode was active.
    pub dry_run: bool,
    /// Total matched targets.
    pub matched_assets: usize,
    /// Target variant ID selector.
    pub target_variant: String,
    /// Scene/burst clusters.
    pub clusters: Vec<EditClusterSummary>,
    /// Summary counters.
    pub summary: EditPlanSummary,
    /// Per-target planned edits.
    pub items: Vec<EditPlanItem>,
    /// Optional explain diagnostics (`--explain`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explain: Vec<String>,
}

/// Per-asset failure recorded in `--best-effort` batch execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchEditFailure {
    /// Asset ID.
    pub asset_id: AssetId,
    /// Variant ID.
    pub variant_id: VariantId,
    /// Error detail.
    pub error: String,
}

/// Structured commit report returned after executing a bulk edit (`mudroom.batch_edit_report@v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchEditReport {
    /// Schema tag (`"mudroom.batch_edit_report@v1"`).
    pub schema: String,
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Atomic CRDT batch identifier.
    pub batch_id: BatchId,
    /// Number of variants committed.
    pub updated: usize,
    /// Number of unchanged targets skipped.
    pub unchanged: usize,
    /// Number of targets with clamped parameters.
    pub clamped: usize,
    /// Asset/variant pairs flagged as outliers for triage.
    pub outliers: Vec<EditPlanItem>,
    /// Non-fatal failures under `--best-effort`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<BatchEditFailure>,
    /// Optional generated contact-sheet image paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contact_sheets: Vec<PathBuf>,
}

/// Streaming NDJSON line emitted during bulk edit runs (`mudroom.batch_progress@v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchProgressEvent {
    /// Schema tag (`"mudroom.batch_progress@v1"`).
    pub schema: String,
    /// Batch ID (or `"dry-run"`).
    pub batch_id: String,
    /// Completed count.
    pub done: usize,
    /// Total count.
    pub total: usize,
    /// Asset ID.
    pub asset_id: AssetId,
    /// Variant ID.
    pub variant_id: VariantId,
    /// Cluster ID.
    pub cluster_id: String,
    /// Per-item status.
    pub status: String,
}

/// Conflict policy when `undo_batch` encounters post-batch modifications on a touched variant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Fail without mutating if any touched `(asset_id, variant_id)` was modified or deleted later.
    #[default]
    Abort,
    /// Skip conflicted items and revert all non-conflicted items in the batch.
    Skip,
    /// Force reverting modified variants (deleted assets still stay protected unless active).
    Force,
}

/// Report returned by [`undo_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoBatchReport {
    /// Reverted batch ID.
    pub reverted_batch_id: BatchId,
    /// New compensating batch ID (can itself be undone to redo).
    pub undo_batch_id: BatchId,
    /// Number of variants restored to prior state.
    pub restored_variants: usize,
    /// Number of newly-created virtual copies tombstoned.
    pub removed_variants: usize,
    /// Conflicted `(asset_id, variant_id)` entries encountered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<VariantRef>,
    /// Conflicted items skipped under [`ConflictPolicy::Skip`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<VariantRef>,
    /// Number of non-variant fields (metadata, tags, collections, workspace docs) restored.
    #[serde(default)]
    pub restored_fields: usize,
    /// Linked proposal ID when reverting a proposal-backed batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_proposal_id: Option<ProposalId>,
    /// All conflicted register keys across variants, asset fields, collections, and workspace docs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub register_conflicts: Vec<TargetRegisterKey>,
    /// All conflicted register keys skipped under [`ConflictPolicy::Skip`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub register_skipped: Vec<TargetRegisterKey>,
}

/// Bounded concurrency & memory options for bulk `mud edit` execution.
#[derive(Debug, Clone)]
pub struct BatchExecOptions {
    /// Resource preset controlling max threads.
    pub preset: ResourcePreset,
    /// Optional explicit worker thread override (`1..=64`).
    pub threads: Option<usize>,
    /// Maximum memory budget across workers.
    pub budget: ResourceBudget,
    /// Scene/burst capture gap threshold in seconds (default `120`).
    pub cluster_gap_secs: i64,
    /// Optional foreground activity guard (`FgGuard` yields background proxy work).
    pub fg_active: Option<Arc<AtomicBool>>,
    /// Search roots / checkout directory for resolving relative physical file paths.
    pub search_roots: Vec<PathBuf>,
}

impl Default for BatchExecOptions {
    fn default() -> Self {
        Self {
            preset: ResourcePreset::Balanced,
            threads: None,
            budget: ResourceBudget::default(),
            cluster_gap_secs: 120,
            fg_active: None,
            search_roots: Vec::new(),
        }
    }
}

impl BatchExecOptions {
    /// Computes bounded `rayon` worker thread count from `preset` and `threads`.
    pub fn effective_threads(&self) -> usize {
        if let Some(t) = self.threads {
            return t.clamp(1, 64);
        }
        let cores = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(1, 16);
        match self.preset {
            ResourcePreset::Quiet => 2.min(cores),
            ResourcePreset::Balanced => cores.min(16),
            ResourcePreset::Ludicrous => 16,
        }
    }
}

/// Target selector over [`CatalogState`].
#[derive(Debug, Clone, Default)]
pub enum EditSelector {
    /// Unified Search DSL query string.
    Query(String),
    /// Explicit asset IDs (or unambiguous hex prefixes).
    Assets(Vec<AssetId>),
    /// Collection ID or name.
    Collection(String),
    /// All active assets.
    #[default]
    All,
}

/// Selects and canonically orders target `(Asset, VariantId)` items from `state`.
pub fn select_edit_targets(
    state: &CatalogState,
    selector: &EditSelector,
    variant_selector: &str,
    fork_from: Option<&VariantId>,
) -> Result<Vec<(Asset, VariantId, bool)>> {
    let all = state.active_assets();
    let mut matched: Vec<Asset> = match selector {
        EditSelector::All => all,
        EditSelector::Assets(ids) => {
            let set: BTreeSet<AssetKey> = ids
                .iter()
                .map(|id| AssetKey(state.resolve_alias_id(*id)))
                .collect();
            all.into_iter()
                .filter(|a| set.contains(&AssetKey(a.id)))
                .collect()
        }
        EditSelector::Query(q) => {
            let parsed =
                parse_query(q).map_err(|e| CatalogError::invalid_field("query", e.to_string()))?;
            let pred = SmartPredicate::from_parsed_query(&parsed)?;
            match pred {
                None => all,
                Some(ref p) => all.into_iter().filter(|a| p.matches_in(a, state)).collect(),
            }
        }
        EditSelector::Collection(col_ref) => {
            let col = state
                .active_collections()
                .into_iter()
                .find(|c| c.id.as_str() == col_ref || c.name.eq_ignore_ascii_case(col_ref))
                .ok_or_else(|| CatalogError::NotFound(format!("collection '{col_ref}'")))?;
            match col.kind {
                CollectionKind::Static { items } => {
                    let asset_set: BTreeSet<AssetKey> = items
                        .iter()
                        .map(|it| AssetKey(state.resolve_alias_id(it.asset_id)))
                        .collect();
                    all.into_iter()
                        .filter(|a| asset_set.contains(&AssetKey(a.id)))
                        .collect()
                }
                CollectionKind::Smart { query } => all
                    .into_iter()
                    .filter(|a| query.matches_in(a, state))
                    .collect(),
                CollectionKind::Container => {
                    let child_cols: Vec<CollectionId> = state
                        .active_collections()
                        .into_iter()
                        .filter(|c| c.parent_id.as_ref() == Some(&col.id))
                        .map(|c| c.id)
                        .collect();
                    let mut asset_set = BTreeSet::new();
                    for cid in child_cols {
                        if let Some(child) = state.get_collection(&cid) {
                            match child.kind {
                                CollectionKind::Static { items } => {
                                    for it in items {
                                        asset_set
                                            .insert(AssetKey(state.resolve_alias_id(it.asset_id)));
                                    }
                                }
                                CollectionKind::Smart { query } => {
                                    for a in &all {
                                        if query.matches_in(a, state) {
                                            asset_set.insert(AssetKey(a.id));
                                        }
                                    }
                                }
                                CollectionKind::Container => {}
                            }
                        }
                    }
                    all.into_iter()
                        .filter(|a| asset_set.contains(&AssetKey(a.id)))
                        .collect()
                }
            }
        }
    };

    // Canonical ordering: (capture_time ASC NULLS LAST, primary_filename ASC NULLS LAST, asset_id ASC).
    matched.sort_by(|a, b| {
        let cmp_opt = |x: Option<&str>, y: Option<&str>| match (x, y) {
            (Some(sx), Some(sy)) => sx.cmp(sy),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        let fname = |asset: &Asset| -> Option<String> {
            asset
                .locations
                .iter()
                .filter_map(|l| {
                    l.rel_path
                        .as_str()
                        .rsplit('/')
                        .next()
                        .map(ToOwned::to_owned)
                })
                .min()
        };
        cmp_opt(
            a.metadata.capture_time.as_deref(),
            b.metadata.capture_time.as_deref(),
        )
        .then_with(|| cmp_opt(fname(a).as_deref(), fname(b).as_deref()))
        .then_with(|| a.id.0.as_bytes().cmp(b.id.0.as_bytes()))
    });

    let mut targets = Vec::new();
    if variant_selector == "*" {
        for asset in matched {
            if asset.variants.is_empty() {
                targets.push((asset, VariantId::master(), false));
            } else {
                let mut vids: Vec<VariantId> = asset.variants.keys().cloned().collect();
                vids.sort();
                for vid in vids {
                    targets.push((asset.clone(), vid, false));
                }
            }
        }
        return Ok(targets);
    }

    let vid = VariantId::parse(variant_selector)?;
    for asset in matched {
        if asset.variants.contains_key(&vid) || vid == VariantId::master() {
            targets.push((asset, vid.clone(), false));
        } else if let Some(src_vid) = fork_from {
            if !asset.variants.contains_key(src_vid) && *src_vid != VariantId::master() {
                return Err(CatalogError::NotFound(format!(
                    "source variant '{src_vid}' on asset '{}'",
                    asset.id
                )));
            }
            targets.push((asset, vid.clone(), true));
        } else {
            return Err(CatalogError::NotFound(format!(
                "variant '{vid}' on asset '{}' (pass --fork-from master to create a virtual copy)",
                asset.id
            )));
        }
    }
    Ok(targets)
}

/// Groups ordered target assets into deterministic scene/burst clusters based on capture-time
/// gap, `PairKey`, and `(camera_make, camera_model, lens)`.
pub fn cluster_targets(
    targets: &[(Asset, VariantId, bool)],
    cluster_gap_secs: i64,
) -> (Vec<String>, Vec<EditClusterSummary>) {
    let gap_ms = cluster_gap_secs.max(1).saturating_mul(1_000);
    let mut labels = Vec::with_capacity(targets.len());
    let mut summaries: Vec<EditClusterSummary> = Vec::new();

    let mut cur_idx = 0usize;
    let mut prev_ms: Option<i64> = None;
    let mut prev_cam: Option<(Option<String>, Option<String>, Option<String>)> = None;
    let mut prev_group: Option<String> = None;

    for (asset, _, _) in targets {
        let cur_ms = asset
            .metadata
            .capture_time
            .as_deref()
            .and_then(parse_timestamp_utc_ms);
        let cur_cam = (
            asset.metadata.camera_make.clone(),
            asset.metadata.camera_model.clone(),
            asset.metadata.lens.clone(),
        );
        let cur_group = asset.pair_key.as_ref().and_then(|pk| pk.group_id.clone());

        let same_group = cur_group.is_some() && cur_group == prev_group;
        let start_new = if cur_idx == 0 {
            true
        } else if same_group {
            false
        } else {
            let cam_changed = prev_cam.as_ref().is_some_and(|p| *p != cur_cam);
            let time_jumped = match (prev_ms, cur_ms) {
                (Some(pm), Some(cm)) => (cm - pm).abs() > gap_ms,
                _ => false,
            };
            cam_changed || time_jumped
        };

        if start_new {
            cur_idx += 1;
            let cid = format!("cl_{cur_idx:02}");
            summaries.push(EditClusterSummary {
                cluster_id: cid,
                count: 0,
                start_time: asset.metadata.capture_time.clone(),
                camera: asset.metadata.camera_model.clone(),
            });
        }

        if let Some(last) = summaries.last_mut() {
            last.count += 1;
            labels.push(last.cluster_id.clone());
        }
        prev_ms = cur_ms;
        prev_cam = Some(cur_cam);
        prev_group = cur_group;
    }

    (labels, summaries)
}

/// Resolves an accessible local file path for `asset` across its physical bindings and `search_roots`.
pub fn resolve_local_asset_path(asset: &Asset, search_roots: &[PathBuf]) -> Option<PathBuf> {
    let mut ranked: Vec<&crate::model::LocationBinding> = asset.locations.iter().collect();
    ranked.sort_by_key(|loc| {
        let role_rank = match loc.role {
            mudroom_core::LocationRole::Original => 0,
            mudroom_core::LocationRole::BackupCopy => 1,
            mudroom_core::LocationRole::SmartPreview => 2,
            mudroom_core::LocationRole::PreviewCache => 3,
        };
        (u8::from(!loc.present), role_rank)
    });

    for loc in ranked {
        let uri_str = loc.endpoint_uri.as_str();
        if let Some(raw_root) = uri_str.strip_prefix("file://") {
            let base = PathBuf::from(raw_root);
            let candidate = base.join(loc.rel_path.as_str());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        for root in search_roots {
            let candidate = root.join(loc.rel_path.as_str());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_bounded_parallel<T, F>(
    opts: &BatchExecOptions,
    items: &[T],
    op: F,
) -> Result<Vec<Result<()>>>
where
    T: Sync,
    F: Fn(usize, &T) -> Result<()> + Sync,
{
    let threads = opts.effective_threads();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .map_err(|e| CatalogError::Io(format!("build rayon pool: {e}")))?;

    let fg_flag = opts.fg_active.as_deref();
    let quiet_ms = match IdleSyncPolicy::adaptive_default() {
        IdleSyncPolicy::Adaptive {
            quiet_window_ms, ..
        } => quiet_window_ms.saturating_mul(4),
        _ => 200,
    };

    let results = pool.install(|| {
        items
            .par_iter()
            .enumerate()
            .map(|(idx, item)| {
                if let Some(flag) = fg_flag
                    && flag.load(Ordering::Acquire)
                {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(quiet_ms);
                    while flag.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                op(idx, item)
            })
            .collect()
    });
    Ok(results)
}

/// Plans an [`EditPatch`] across selected assets in parallel (using bounded `rayon` + `FgGuard`
/// and `ResourceBudget` when decoding proxies for [`AutoOp`]s), returning an [`EditPlan`] without
/// mutating `state`.
pub fn plan_edit_patch(
    state: &CatalogState,
    selector: &EditSelector,
    variant_selector: &str,
    fork_from: Option<&VariantId>,
    patch: &EditPatch,
    command: impl Into<String>,
    opts: &BatchExecOptions,
) -> Result<EditPlan> {
    let targets = select_edit_targets(state, selector, variant_selector, fork_from)?;
    let (cluster_labels, clusters) = cluster_targets(&targets, opts.cluster_gap_secs);
    let need_pixels = !patch.auto_ops.is_empty();

    let per_item_res: std::sync::Mutex<Vec<Option<Result<EditPlanItem>>>> =
        std::sync::Mutex::new(vec![None; targets.len()]);

    let _ = run_bounded_parallel(opts, &targets, |idx, (asset, vid, creates)| {
        let work = (|| -> Result<EditPlanItem> {
            let base_variant = if *creates {
                let src_id = fork_from.cloned().unwrap_or_else(VariantId::master);
                asset
                    .variants
                    .get(&src_id)
                    .cloned()
                    .unwrap_or_else(Variant::master)
            } else {
                asset
                    .variants
                    .get(vid)
                    .cloned()
                    .unwrap_or_else(Variant::master)
            };
            let before = base_variant.edit_delta.clone();
            let frame_opt = if need_pixels {
                if let Some(p) = resolve_local_asset_path(asset, &opts.search_roots) {
                    Some(decode_path_to_linear(&p, &opts.budget, true)?)
                } else {
                    None
                }
            } else {
                None
            };
            let relative_wb = before.wb_temp_k.is_some_and(|v| v < 1800.0);
            let resolved = resolve_edit_patch(&before, patch, frame_opt.as_ref(), relative_wb)?;
            let look_profile_id = match &patch.look_profile_id {
                Some(PatchValue::Set(s)) => Some(s.clone()),
                Some(PatchValue::Clear) => None,
                None => base_variant.look_profile_id.clone(),
            };
            let changed = *creates
                || resolved.after != before
                || look_profile_id != base_variant.look_profile_id;
            let solve_status = if resolved.clamped_fields.is_empty() {
                "applied".to_owned()
            } else {
                "clamped".to_owned()
            };
            Ok(EditPlanItem {
                asset_id: asset.id,
                variant_id: vid.clone(),
                cluster_id: cluster_labels[idx].clone(),
                solve_status,
                changed,
                before,
                after: resolved.after,
                look_profile_id,
                creates_variant: *creates,
                variant_name: None,
                clamped_fields: resolved.clamped_fields,
                reasons: Vec::new(),
            })
        })();
        if let Ok(mut guard) = per_item_res.lock() {
            guard[idx] = Some(work);
        }
        Ok(())
    })?;

    let mut items = Vec::with_capacity(targets.len());
    let mut summary = EditPlanSummary::default();
    let slots = per_item_res
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for slot in slots {
        let item = slot.ok_or_else(|| CatalogError::Io("missing edit plan slot".into()))??;
        if item.changed {
            summary.would_update += 1;
        } else {
            summary.unchanged += 1;
        }
        if !item.clamped_fields.is_empty() {
            summary.predicted_clamped += 1;
        }
        items.push(item);
    }

    Ok(EditPlan {
        schema: EDIT_PLAN_SCHEMA.to_owned(),
        catalog_id: state.catalog_id.clone(),
        command: command.into(),
        dry_run: true,
        matched_assets: items.len(),
        target_variant: variant_selector.to_owned(),
        clusters,
        summary,
        items,
        explain: vec![format!(
            "bounded_threads={} cluster_gap_secs={}",
            opts.effective_threads(),
            opts.cluster_gap_secs
        )],
    })
}

/// Options controlling deterministic [`LookProfile`] matching (`mud edit match-look`).
#[derive(Debug, Clone)]
pub struct MatchLookOptions {
    /// Target [`LookProfile`].
    pub profile: LookProfile,
    /// Identifier stored in `Variant.look_profile_id`.
    pub look_profile_id: String,
    /// Optional creative `.cube` LUT matched to `profile.creative_lut`.
    pub creative_lut: Option<CubeLut>,
    /// Apply bilateral temporal smoothing (`smooth_edit_deltas`) within each burst cluster.
    pub smooth_bursts: bool,
    /// Temporal smoothing options.
    pub smooth_options: TemporalSmoothOptions,
}

/// Extracts a [`LookProfile`] from a local hero asset or image file.
pub fn extract_look_profile_from_path(path: &Path, budget: &ResourceBudget) -> Result<LookProfile> {
    let frame = decode_path_to_linear(path, budget, true)?;
    extract_look_profile(frame.width, frame.height, &frame.rgba_f32, budget)
        .map_err(|e| CatalogError::Io(format!("extract_look_profile: {e}")))
}

/// Plans deterministic `LookProfile` matching (`solve_look_profile` + optional burst smoothing)
/// across selected targets in parallel without mutating `state`.
pub fn plan_match_look(
    state: &CatalogState,
    selector: &EditSelector,
    variant_selector: &str,
    fork_from: Option<&VariantId>,
    match_opts: &MatchLookOptions,
    command: impl Into<String>,
    exec_opts: &BatchExecOptions,
) -> Result<EditPlan> {
    let targets = select_edit_targets(state, selector, variant_selector, fork_from)?;
    let (cluster_labels, clusters) = cluster_targets(&targets, exec_opts.cluster_gap_secs);

    let solves_mutex: std::sync::Mutex<Vec<Option<Result<SolveResult>>>> =
        std::sync::Mutex::new(vec![None; targets.len()]);

    let _ = run_bounded_parallel(exec_opts, &targets, |idx, (asset, _, _)| {
        let work = (|| -> Result<SolveResult> {
            let Some(path) = resolve_local_asset_path(asset, &exec_opts.search_roots) else {
                return Err(CatalogError::NotFound(format!(
                    "no readable local file for asset '{}'",
                    asset.id
                )));
            };
            let frame = decode_path_to_linear(&path, &exec_opts.budget, true)?;
            if let Some(ref lut) = match_opts.creative_lut {
                solve_look_profile_with_lut(
                    frame.width,
                    frame.height,
                    &frame.rgba_f32,
                    &match_opts.profile,
                    Some(lut),
                    &exec_opts.budget,
                )
            } else {
                solve_look_profile(
                    frame.width,
                    frame.height,
                    &frame.rgba_f32,
                    &match_opts.profile,
                    &exec_opts.budget,
                )
            }
            .map_err(|e| CatalogError::Io(format!("solve_look_profile: {e}")))
        })();
        if let Ok(mut guard) = solves_mutex.lock() {
            guard[idx] = Some(work);
        }
        Ok(())
    })?;

    let raw_slots = solves_mutex
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut solve_results: Vec<SolveResult> = Vec::with_capacity(targets.len());
    for slot in raw_slots {
        solve_results.push(slot.ok_or_else(|| CatalogError::Io("missing solve slot".into()))??);
    }

    if match_opts.smooth_bursts && !solve_results.is_empty() {
        let mut start = 0usize;
        while start < targets.len() {
            let cid = &cluster_labels[start];
            let mut end = start + 1;
            while end < targets.len() && &cluster_labels[end] == cid {
                end += 1;
            }
            if end - start > 1 {
                let smoothed =
                    smooth_edit_deltas(&solve_results[start..end], &match_opts.smooth_options)
                        .map_err(|e| CatalogError::Io(format!("smooth_edit_deltas: {e}")))?;
                for (offset, d) in smoothed.into_iter().enumerate() {
                    solve_results[start + offset].delta = d;
                }
            }
            start = end;
        }
    }

    let mut items = Vec::with_capacity(targets.len());
    let mut summary = EditPlanSummary::default();
    for (idx, ((asset, vid, creates), solve)) in
        targets.iter().zip(solve_results.iter()).enumerate()
    {
        let base_variant = if *creates {
            let src_id = fork_from.cloned().unwrap_or_else(VariantId::master);
            asset
                .variants
                .get(&src_id)
                .cloned()
                .unwrap_or_else(Variant::master)
        } else {
            asset
                .variants
                .get(vid)
                .cloned()
                .unwrap_or_else(Variant::master)
        };
        let before = base_variant.edit_delta.clone();
        let after = libimg_solve_to_mudroom(solve, None);
        let status_str = match solve.status {
            SolveStatus::Matched => "matched",
            SolveStatus::Clamped => {
                summary.predicted_clamped += 1;
                "clamped"
            }
            SolveStatus::Outlier => {
                summary.predicted_outliers += 1;
                "outlier"
            }
        };
        let reasons: Vec<String> = solve
            .reasons
            .iter()
            .map(|r| format!("{r:?}").to_lowercase())
            .collect();
        let changed = *creates
            || after != before
            || base_variant.look_profile_id.as_deref() != Some(match_opts.look_profile_id.as_str());
        if changed {
            summary.would_update += 1;
        } else {
            summary.unchanged += 1;
        }
        items.push(EditPlanItem {
            asset_id: asset.id,
            variant_id: vid.clone(),
            cluster_id: cluster_labels[idx].clone(),
            solve_status: status_str.to_owned(),
            changed,
            before,
            after,
            look_profile_id: Some(match_opts.look_profile_id.clone()),
            creates_variant: *creates,
            variant_name: None,
            clamped_fields: Vec::new(),
            reasons,
        });
    }

    Ok(EditPlan {
        schema: EDIT_PLAN_SCHEMA.to_owned(),
        catalog_id: state.catalog_id.clone(),
        command: command.into(),
        dry_run: true,
        matched_assets: items.len(),
        target_variant: variant_selector.to_owned(),
        clusters,
        summary,
        items,
        explain: vec![format!(
            "smooth_bursts={} bounded_threads={}",
            match_opts.smooth_bursts,
            exec_opts.effective_threads()
        )],
    })
}

/// Commits an [`EditPlan`] atomically into `state` under a single [`BatchId`], emitting
/// [`CatalogOp::RecordBatchMeta`] (with pre-batch snapshots) and per-variant [`CatalogOp::UpsertVariant`]
/// events (never clobbering `foreign_passthrough`).
pub fn commit_edit_plan(
    state: &mut CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
    plan: &EditPlan,
    query: Option<String>,
) -> Result<(Vec<CatalogEvent>, BatchEditReport)> {
    let changed_items: Vec<&EditPlanItem> = plan.items.iter().filter(|i| i.changed).collect();
    let first_ts = clock.tick(now_ms);
    let actor_id = first_ts.actor_id.clone();
    let batch_id = BatchId::generate(&actor_id, first_ts.wall_ms, first_ts.logical, &plan.command);
    let mut prior_variants = Vec::with_capacity(changed_items.len());
    let mut pending_ops = Vec::with_capacity(changed_items.len());

    for item in &changed_items {
        item.after.validate()?;
        let asset = state
            .get_asset(item.asset_id)
            .ok_or_else(|| CatalogError::NotFound(format!("asset '{}'", item.asset_id)))?;
        let existing = asset.variants.get(&item.variant_id).cloned();
        let prior_rev = state.winning_variant_head(asset.id, &item.variant_id);
        prior_variants.push(BatchPriorVariant {
            asset_id: asset.id,
            variant_id: item.variant_id.clone(),
            prior: existing.clone(),
            prior_rev,
            emitted_rev: None,
        });

        let mut next_var = existing.unwrap_or_else(|| Variant {
            id: item.variant_id.clone(),
            name: item.variant_name.clone(),
            is_master: item.variant_id == VariantId::master(),
            look_profile_id: None,
            edit_delta: EditDelta::default(),
            foreign_passthrough: BTreeMap::new(),
        });
        next_var.edit_delta = item.after.clone();
        next_var.look_profile_id = item.look_profile_id.clone();
        if item.variant_name.is_some() {
            next_var.name = item.variant_name.clone();
        }
        next_var.validate()?;
        pending_ops.push((asset.id, next_var));
    }

    let meta_ts = clock.tick(now_ms);
    let mut batch_events = Vec::with_capacity(pending_ops.len());
    for (idx, (asset_id, variant)) in pending_ops.into_iter().enumerate() {
        let base_revs = state.winning_variant_base_revs(asset_id, &variant.id);
        let ts = clock.tick(now_ms);
        if let Some(pv) = prior_variants.get_mut(idx) {
            pv.emitted_rev = Some(ts.clone());
        }
        batch_events.push(CatalogEvent::with_batch(
            ts,
            batch_id.clone(),
            CatalogOp::UpsertVariant {
                asset_id,
                variant,
                base_revs,
            },
        )?);
    }

    let mut events = Vec::with_capacity(batch_events.len() + 1);
    let meta = BatchMeta {
        batch_id: batch_id.clone(),
        actor_id,
        created_wall_ms: now_ms,
        command: plan.command.clone(),
        query,
        target_variant: Some(plan.target_variant.clone()),
        reverted_batch_id: None,
        target_count: batch_events.len(),
        prior_variants,
        prior_asset_fields: Vec::new(),
        prior_collections: Vec::new(),
        prior_workspace_docs: Vec::new(),
        proposal_id: None,
    };
    events.push(CatalogEvent::with_batch(
        meta_ts,
        batch_id.clone(),
        CatalogOp::RecordBatchMeta { meta },
    )?);
    events.extend(batch_events);

    state.apply_events(&events)?;

    let outliers: Vec<EditPlanItem> = plan
        .items
        .iter()
        .filter(|i| matches!(i.solve_status.as_str(), "outlier" | "clamped"))
        .cloned()
        .collect();
    let clamped = plan
        .items
        .iter()
        .filter(|i| !i.clamped_fields.is_empty() || i.solve_status == "clamped")
        .count();

    let report = BatchEditReport {
        schema: BATCH_EDIT_REPORT_SCHEMA.to_owned(),
        catalog_id: state.catalog_id.clone(),
        batch_id,
        updated: changed_items.len(),
        unchanged: plan.items.len().saturating_sub(changed_items.len()),
        clamped,
        outliers,
        failed: Vec::new(),
        contact_sheets: Vec::new(),
    };

    Ok((events, report))
}

fn asset_field_register_key(canon_id: AssetId, val: &PriorAssetFieldValue) -> TargetRegisterKey {
    match val {
        PriorAssetFieldValue::Rating { .. } => {
            TargetRegisterKey::AssetRating { asset_id: canon_id }
        }
        PriorAssetFieldValue::Flag { .. } => TargetRegisterKey::AssetFlag { asset_id: canon_id },
        PriorAssetFieldValue::ColorLabel { .. } => {
            TargetRegisterKey::AssetColorLabel { asset_id: canon_id }
        }
        PriorAssetFieldValue::Title { .. } => TargetRegisterKey::AssetTitle { asset_id: canon_id },
        PriorAssetFieldValue::Description { .. } => {
            TargetRegisterKey::AssetDescription { asset_id: canon_id }
        }
        PriorAssetFieldValue::Tag { tag, .. } => TargetRegisterKey::AssetTag {
            asset_id: canon_id,
            tag: tag.clone(),
        },
        PriorAssetFieldValue::TypedTag { key, .. } => TargetRegisterKey::AssetTypedTag {
            asset_id: canon_id,
            key: key.clone(),
        },
        PriorAssetFieldValue::CollectionItem {
            collection_id,
            variant_id,
            ..
        } => TargetRegisterKey::CollectionItem {
            collection_id: collection_id.clone(),
            item: VariantRef {
                asset_id: canon_id,
                variant_id: variant_id.clone(),
            },
        },
    }
}

fn event_register_keys(state: &CatalogState, op: &CatalogOp) -> Vec<TargetRegisterKey> {
    match op {
        CatalogOp::SetRating { asset_id, .. } => vec![TargetRegisterKey::AssetRating {
            asset_id: state.resolve_alias_id(*asset_id),
        }],
        CatalogOp::SetFlag { asset_id, .. } => vec![TargetRegisterKey::AssetFlag {
            asset_id: state.resolve_alias_id(*asset_id),
        }],
        CatalogOp::SetColorLabel { asset_id, .. } => vec![TargetRegisterKey::AssetColorLabel {
            asset_id: state.resolve_alias_id(*asset_id),
        }],
        CatalogOp::SetTitle { asset_id, .. } => vec![TargetRegisterKey::AssetTitle {
            asset_id: state.resolve_alias_id(*asset_id),
        }],
        CatalogOp::SetDescription { asset_id, .. } => vec![TargetRegisterKey::AssetDescription {
            asset_id: state.resolve_alias_id(*asset_id),
        }],
        CatalogOp::AddTag { asset_id, tag } | CatalogOp::RemoveTag { asset_id, tag } => {
            vec![TargetRegisterKey::AssetTag {
                asset_id: state.resolve_alias_id(*asset_id),
                tag: tag.clone(),
            }]
        }
        CatalogOp::SetTypedTag { asset_id, key, .. }
        | CatalogOp::EditTypedTagProvenance { asset_id, key, .. } => {
            vec![TargetRegisterKey::AssetTypedTag {
                asset_id: state.resolve_alias_id(*asset_id),
                key: key.clone(),
            }]
        }
        CatalogOp::UpsertVariant {
            asset_id, variant, ..
        } => vec![TargetRegisterKey::AssetVariant {
            asset_id: state.resolve_alias_id(*asset_id),
            variant_id: variant.id.clone(),
        }],
        CatalogOp::RemoveVariant {
            asset_id,
            variant_id,
            ..
        } => vec![TargetRegisterKey::AssetVariant {
            asset_id: state.resolve_alias_id(*asset_id),
            variant_id: variant_id.clone(),
        }],
        CatalogOp::UpsertCollection { id, .. } | CatalogOp::RemoveCollection { id } => {
            vec![TargetRegisterKey::Collection {
                collection_id: id.clone(),
            }]
        }
        CatalogOp::AddCollectionItem {
            collection_id,
            item,
            ..
        }
        | CatalogOp::RemoveCollectionItem {
            collection_id,
            item,
        } => vec![TargetRegisterKey::CollectionItem {
            collection_id: collection_id.clone(),
            item: VariantRef {
                asset_id: state.resolve_alias_id(item.asset_id),
                variant_id: item.variant_id.clone(),
            },
        }],
        CatalogOp::UpsertWorkspaceDoc {
            namespace, doc_id, ..
        }
        | CatalogOp::RemoveWorkspaceDoc { namespace, doc_id } => {
            vec![TargetRegisterKey::WorkspaceDoc {
                namespace: namespace.clone(),
                doc_id: doc_id.clone(),
            }]
        }
        _ => Vec::new(),
    }
}

/// Atomically reverts `batch_id` using compensating HLC CRDT events (`undo_batch`), restoring
/// exact prior per-asset [`EditDelta`]/[`Variant`], metadata, tag, collection, and workspace doc
/// state without touching unrelated post-batch edits and enforcing [`ConflictPolicy`].
pub fn undo_batch(
    state: &mut CatalogState,
    events_log: &[CatalogEvent],
    clock: &mut HlcClock,
    now_ms: i64,
    batch_id: &BatchId,
    conflict_policy: ConflictPolicy,
) -> Result<(Vec<CatalogEvent>, UndoBatchReport)> {
    let meta = state
        .get_batch(batch_id)
        .cloned()
        .ok_or_else(|| CatalogError::NotFound(format!("batch '{batch_id}'")))?;

    // Determine the latest HLC timestamp belonging to `batch_id` per target register
    // (or overall batch timestamp) from `events_log`, falling back to `emitted_rev` and
    // `state.batch_max_ts` when `events_log` was compacted or re-seeded.
    let mut batch_max_ts_by_key: BTreeMap<TargetRegisterKey, HlcTimestamp> = BTreeMap::new();
    let mut global_batch_max_ts: Option<HlcTimestamp> = state.batch_max_ts.get(batch_id).cloned();
    for pv in &meta.prior_variants {
        if let Some(ref er) = pv.emitted_rev {
            let key = TargetRegisterKey::AssetVariant {
                asset_id: state.resolve_alias_id(pv.asset_id),
                variant_id: pv.variant_id.clone(),
            };
            batch_max_ts_by_key.insert(key, er.clone());
            if global_batch_max_ts.as_ref().is_none_or(|cur| er > cur) {
                global_batch_max_ts = Some(er.clone());
            }
        }
    }
    for pf in &meta.prior_asset_fields {
        if let Some(ref er) = pf.emitted_rev {
            let canon = state.resolve_alias_id(pf.asset_id);
            let key = asset_field_register_key(canon, &pf.value);
            batch_max_ts_by_key.insert(key, er.clone());
            if global_batch_max_ts.as_ref().is_none_or(|cur| er > cur) {
                global_batch_max_ts = Some(er.clone());
            }
        }
    }
    for pc in &meta.prior_collections {
        if let Some(ref er) = pc.emitted_rev {
            let key = TargetRegisterKey::Collection {
                collection_id: pc.collection_id.clone(),
            };
            batch_max_ts_by_key.insert(key, er.clone());
            if global_batch_max_ts.as_ref().is_none_or(|cur| er > cur) {
                global_batch_max_ts = Some(er.clone());
            }
        }
    }
    for pw in &meta.prior_workspace_docs {
        if let Some(ref er) = pw.emitted_rev {
            let key = TargetRegisterKey::WorkspaceDoc {
                namespace: pw.namespace.clone(),
                doc_id: pw.doc_id.clone(),
            };
            batch_max_ts_by_key.insert(key, er.clone());
            if global_batch_max_ts.as_ref().is_none_or(|cur| er > cur) {
                global_batch_max_ts = Some(er.clone());
            }
        }
    }

    for ev in events_log {
        if ev.batch_id.as_ref() != Some(batch_id) {
            continue;
        }
        if global_batch_max_ts.as_ref().is_none_or(|cur| &ev.ts > cur) {
            global_batch_max_ts = Some(ev.ts.clone());
        }
        for key in event_register_keys(state, &ev.op) {
            let entry = batch_max_ts_by_key.entry(key);
            entry
                .and_modify(|cur| {
                    if &ev.ts > cur {
                        *cur = ev.ts.clone();
                    }
                })
                .or_insert_with(|| ev.ts.clone());
        }
    }

    let mut variant_conflicts: Vec<VariantRef> = Vec::new();
    let mut register_conflicts: Vec<TargetRegisterKey> = Vec::new();

    let mut touched_variant_keys: BTreeSet<(AssetKey, VariantId)> = BTreeSet::new();
    let mut touched_register_keys: BTreeSet<TargetRegisterKey> = BTreeSet::new();
    let mut created_collection_ids: BTreeSet<CollectionId> = BTreeSet::new();

    for pv in &meta.prior_variants {
        let canon = state.resolve_alias_id(pv.asset_id);
        touched_variant_keys.insert((AssetKey(canon), pv.variant_id.clone()));
        touched_register_keys.insert(TargetRegisterKey::AssetVariant {
            asset_id: canon,
            variant_id: pv.variant_id.clone(),
        });
    }
    for pf in &meta.prior_asset_fields {
        let canon = state.resolve_alias_id(pf.asset_id);
        touched_register_keys.insert(asset_field_register_key(canon, &pf.value));
    }
    for pc in &meta.prior_collections {
        touched_register_keys.insert(TargetRegisterKey::Collection {
            collection_id: pc.collection_id.clone(),
        });
        if pc.prior.is_none() {
            created_collection_ids.insert(pc.collection_id.clone());
        }
    }
    for pw in &meta.prior_workspace_docs {
        touched_register_keys.insert(TargetRegisterKey::WorkspaceDoc {
            namespace: pw.namespace.clone(),
            doc_id: pw.doc_id.clone(),
        });
    }

    let record_conflict =
        |key: TargetRegisterKey,
         variant_conflicts: &mut Vec<VariantRef>,
         register_conflicts: &mut Vec<TargetRegisterKey>| {
            if let TargetRegisterKey::AssetVariant {
                asset_id,
                ref variant_id,
            } = key
            {
                variant_conflicts.push(VariantRef {
                    asset_id,
                    variant_id: variant_id.clone(),
                });
            }
            register_conflicts.push(key);
        };

    // Scan `events_log` for any later event (`ts > batch_ts`) mutating a touched register,
    // deleting a touched asset, or removing a touched collection.
    for ev in events_log {
        if ev.batch_id.as_ref() == Some(batch_id) {
            continue;
        }
        match &ev.op {
            CatalogOp::DeleteAsset { asset_id } => {
                let canon = state.resolve_alias_id(*asset_id);
                for key in &touched_register_keys {
                    let touches_asset = match key {
                        TargetRegisterKey::AssetRating { asset_id }
                        | TargetRegisterKey::AssetFlag { asset_id }
                        | TargetRegisterKey::AssetColorLabel { asset_id }
                        | TargetRegisterKey::AssetTitle { asset_id }
                        | TargetRegisterKey::AssetDescription { asset_id }
                        | TargetRegisterKey::AssetTag { asset_id, .. }
                        | TargetRegisterKey::AssetTypedTag { asset_id, .. }
                        | TargetRegisterKey::AssetVariant { asset_id, .. } => *asset_id == canon,
                        TargetRegisterKey::CollectionItem { item, .. } => item.asset_id == canon,
                        _ => false,
                    };
                    if touches_asset
                        && batch_max_ts_by_key
                            .get(key)
                            .or(global_batch_max_ts.as_ref())
                            .is_some_and(|bts| &ev.ts > bts)
                    {
                        record_conflict(
                            key.clone(),
                            &mut variant_conflicts,
                            &mut register_conflicts,
                        );
                    }
                }
            }
            CatalogOp::RemoveCollection { id } => {
                for key in &touched_register_keys {
                    let touches_col = match key {
                        TargetRegisterKey::Collection { collection_id }
                        | TargetRegisterKey::CollectionItem { collection_id, .. } => {
                            collection_id == id
                        }
                        _ => false,
                    };
                    if touches_col
                        && batch_max_ts_by_key
                            .get(key)
                            .or(global_batch_max_ts.as_ref())
                            .is_some_and(|bts| &ev.ts > bts)
                    {
                        record_conflict(
                            key.clone(),
                            &mut variant_conflicts,
                            &mut register_conflicts,
                        );
                    }
                }
            }
            CatalogOp::AddCollectionItem { collection_id, .. }
                if created_collection_ids.contains(collection_id) =>
            {
                let col_key = TargetRegisterKey::Collection {
                    collection_id: collection_id.clone(),
                };
                if batch_max_ts_by_key
                    .get(&col_key)
                    .or(global_batch_max_ts.as_ref())
                    .is_some_and(|bts| &ev.ts > bts)
                {
                    record_conflict(col_key, &mut variant_conflicts, &mut register_conflicts);
                }
                for key in event_register_keys(state, &ev.op) {
                    if touched_register_keys.contains(&key)
                        && batch_max_ts_by_key
                            .get(&key)
                            .or(global_batch_max_ts.as_ref())
                            .is_some_and(|bts| &ev.ts > bts)
                    {
                        record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
                    }
                }
            }
            _ => {
                for key in event_register_keys(state, &ev.op) {
                    if touched_register_keys.contains(&key)
                        && batch_max_ts_by_key
                            .get(&key)
                            .or(global_batch_max_ts.as_ref())
                            .is_some_and(|bts| &ev.ts > bts)
                    {
                        record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
                    }
                }
            }
        }
    }

    // Also treat currently tombstoned assets/collections or CRDT registers newer than `batch_ts`
    // (compacted/re-seeded log fallback) as conflicts.
    for (akey, vid) in &touched_variant_keys {
        let key = TargetRegisterKey::AssetVariant {
            asset_id: akey.0,
            variant_id: vid.clone(),
        };
        if state.get_asset(akey.0).is_none() {
            record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
            continue;
        }
        if let Some(bts) = batch_max_ts_by_key
            .get(&key)
            .or(global_batch_max_ts.as_ref())
            && let Some(vc) = state.assets.get(akey).and_then(|ac| ac.variants.get(vid))
            && vc.max_ts().is_some_and(|vts| &vts > bts)
        {
            record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
        }
    }
    for pf in &meta.prior_asset_fields {
        let canon = state.resolve_alias_id(pf.asset_id);
        let key = asset_field_register_key(canon, &pf.value);
        if state.get_asset(canon).is_none() {
            record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
            continue;
        }
        let Some(bts) = batch_max_ts_by_key
            .get(&key)
            .or(global_batch_max_ts.as_ref())
        else {
            continue;
        };
        let ac = state.assets.get(&AssetKey(canon));
        let newer = match &pf.value {
            PriorAssetFieldValue::Rating { .. } => ac
                .and_then(|a| a.rating.as_ref())
                .is_some_and(|r| &r.ts > bts),
            PriorAssetFieldValue::Flag { .. } => ac
                .and_then(|a| a.flag.as_ref())
                .is_some_and(|r| &r.ts > bts),
            PriorAssetFieldValue::ColorLabel { .. } => ac
                .and_then(|a| a.color_label.as_ref())
                .is_some_and(|r| &r.ts > bts),
            PriorAssetFieldValue::Title { .. } => ac
                .and_then(|a| a.title.as_ref())
                .is_some_and(|r| &r.ts > bts),
            PriorAssetFieldValue::Description { .. } => ac
                .and_then(|a| a.description.as_ref())
                .is_some_and(|r| &r.ts > bts),
            PriorAssetFieldValue::Tag { tag, .. } => ac
                .and_then(|a| a.tags.get(tag))
                .is_some_and(|r| &r.ts > bts),
            PriorAssetFieldValue::TypedTag { key: tk, .. } => {
                ac.and_then(|a| a.typed_tags.get(tk)).is_some_and(|tc| {
                    tc.auto_reg.as_ref().is_some_and(|r| &r.ts > bts)
                        || tc.human_reg.as_ref().is_some_and(|r| &r.ts > bts)
                })
            }
            PriorAssetFieldValue::CollectionItem {
                collection_id,
                variant_id,
                ..
            } => {
                let vref = VariantRef {
                    asset_id: canon,
                    variant_id: variant_id.clone(),
                };
                let cc = state.collections.get(collection_id);
                let restored_in_batch = meta
                    .prior_collections
                    .iter()
                    .any(|pc| &pc.collection_id == collection_id && pc.prior.is_some());
                let col_deleted_later = !restored_in_batch
                    && cc.is_some_and(|c| {
                        c.active.as_ref().is_some_and(|r| !r.value && &r.ts > bts)
                    });
                col_deleted_later
                    || cc
                        .and_then(|c| c.items.get(&vref))
                        .is_some_and(|r| &r.ts > bts)
            }
        };
        if newer {
            record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
        }
    }
    for pc in &meta.prior_collections {
        let key = TargetRegisterKey::Collection {
            collection_id: pc.collection_id.clone(),
        };
        let Some(bts) = batch_max_ts_by_key
            .get(&key)
            .or(global_batch_max_ts.as_ref())
        else {
            continue;
        };
        let cc = state.collections.get(&pc.collection_id);
        let active_ts_bound = global_batch_max_ts
            .as_ref()
            .filter(|g| *g > bts)
            .unwrap_or(bts);
        let col_missing = pc.prior.is_some() && cc.is_none();
        let meta_newer = cc.is_some_and(|c| {
            [
                c.name.as_ref().map(|r| &r.ts),
                c.parent_id.as_ref().map(|r| &r.ts),
                c.role.as_ref().map(|r| &r.ts),
                c.sort_order.as_ref().map(|r| &r.ts),
                c.smart_query.as_ref().map(|r| &r.ts),
            ]
            .into_iter()
            .flatten()
            .any(|ts| ts > bts)
                || c.active.as_ref().is_some_and(|r| &r.ts > active_ts_bound)
        });
        if col_missing || meta_newer {
            record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
        }
    }
    for pw in &meta.prior_workspace_docs {
        let key = TargetRegisterKey::WorkspaceDoc {
            namespace: pw.namespace.clone(),
            doc_id: pw.doc_id.clone(),
        };
        let Some(bts) = batch_max_ts_by_key
            .get(&key)
            .or(global_batch_max_ts.as_ref())
        else {
            continue;
        };
        let wk = WorkspaceDocKey {
            namespace: pw.namespace.clone(),
            doc_id: pw.doc_id.clone(),
        };
        if let Some(wd) = state.workspace_docs.get(&wk) {
            let newer = wd.active.as_ref().is_some_and(|r| &r.ts > bts)
                || wd.doc.as_ref().is_some_and(|r| &r.ts > bts);
            if newer {
                record_conflict(key, &mut variant_conflicts, &mut register_conflicts);
            }
        }
    }

    variant_conflicts.sort_by(|a, b| {
        a.asset_id
            .0
            .as_bytes()
            .cmp(b.asset_id.0.as_bytes())
            .then_with(|| a.variant_id.cmp(&b.variant_id))
    });
    variant_conflicts.dedup();
    register_conflicts.sort();
    register_conflicts.dedup();

    if !register_conflicts.is_empty() && conflict_policy == ConflictPolicy::Abort {
        return Err(CatalogError::Conflict(format!(
            "cannot undo batch '{batch_id}': {} conflicted register(s) modified or deleted after batch",
            register_conflicts.len()
        )));
    }

    let conflict_reg_set: BTreeSet<TargetRegisterKey> =
        register_conflicts.iter().cloned().collect();
    let first_ts = clock.tick(now_ms);
    let actor_id = first_ts.actor_id.clone();
    let undo_batch_id = BatchId::generate(
        &actor_id,
        first_ts.wall_ms,
        first_ts.logical,
        &format!("undo:{batch_id}"),
    );

    let mut undo_prior_variants = Vec::new();
    let mut undo_prior_asset_fields = Vec::new();
    let mut undo_prior_collections = Vec::new();
    let mut undo_prior_workspace_docs = Vec::new();
    let mut op_events = Vec::new();
    let mut skipped = Vec::new();
    let mut register_skipped = Vec::new();
    let mut restored_variants = 0usize;
    let mut removed_variants = 0usize;
    let mut restored_fields = 0usize;

    for pv in &meta.prior_variants {
        let canon_id = state.resolve_alias_id(pv.asset_id);
        let vref = VariantRef {
            asset_id: canon_id,
            variant_id: pv.variant_id.clone(),
        };
        let key = TargetRegisterKey::AssetVariant {
            asset_id: canon_id,
            variant_id: pv.variant_id.clone(),
        };
        let asset_inactive = state.get_asset(canon_id).is_none();
        if asset_inactive
            || (conflict_reg_set.contains(&key) && conflict_policy == ConflictPolicy::Skip)
        {
            skipped.push(vref);
            register_skipped.push(key);
            continue;
        }
        let current_before_undo = state
            .get_asset(canon_id)
            .and_then(|a| a.variants.get(&pv.variant_id).cloned());
        let prior_rev = state.winning_variant_head(canon_id, &pv.variant_id);
        let base_revs = if conflict_policy == ConflictPolicy::Force {
            state
                .assets
                .get(&AssetKey(canon_id))
                .and_then(|ac| ac.variants.get(&pv.variant_id))
                .map(|vc| vc.recipe.heads.keys().cloned().collect())
                .unwrap_or_default()
        } else {
            state.winning_variant_base_revs(canon_id, &pv.variant_id)
        };
        let ts = clock.tick(now_ms);
        let (op, emitted_rev) = match &pv.prior {
            Some(prior_var) => {
                restored_variants += 1;
                (
                    CatalogOp::UpsertVariant {
                        asset_id: canon_id,
                        variant: prior_var.clone(),
                        base_revs,
                    },
                    Some(ts.clone()),
                )
            }
            None => {
                removed_variants += 1;
                (
                    CatalogOp::RemoveVariant {
                        asset_id: canon_id,
                        variant_id: pv.variant_id.clone(),
                        base_revs,
                    },
                    Some(ts.clone()),
                )
            }
        };
        undo_prior_variants.push(BatchPriorVariant {
            asset_id: canon_id,
            variant_id: pv.variant_id.clone(),
            prior: current_before_undo,
            prior_rev,
            emitted_rev,
        });
        op_events.push(CatalogEvent::with_batch(ts, undo_batch_id.clone(), op)?);
    }

    for pf in &meta.prior_asset_fields {
        let canon_id = state.resolve_alias_id(pf.asset_id);
        let key = asset_field_register_key(canon_id, &pf.value);
        let asset_inactive = state.get_asset(canon_id).is_none();
        if asset_inactive
            || (conflict_reg_set.contains(&key) && conflict_policy == ConflictPolicy::Skip)
        {
            register_skipped.push(key);
            continue;
        }
        let ac = state.assets.get(&AssetKey(canon_id));
        match &pf.value {
            PriorAssetFieldValue::Rating { prior } => {
                let cur_val = ac.and_then(|a| a.rating.as_ref()).map(|r| r.value);
                let cur_rev = ac.and_then(|a| a.rating.as_ref()).map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::Rating { prior: cur_val },
                    prior_rev: cur_rev,
                    emitted_rev: Some(ts.clone()),
                });
                op_events.push(CatalogEvent::with_batch(
                    ts,
                    undo_batch_id.clone(),
                    CatalogOp::SetRating {
                        asset_id: canon_id,
                        rating: prior.unwrap_or(Rating::UNRATED),
                    },
                )?);
                restored_fields += 1;
            }
            PriorAssetFieldValue::Flag { prior } => {
                let cur_val = ac.and_then(|a| a.flag.as_ref()).map(|r| r.value);
                let cur_rev = ac.and_then(|a| a.flag.as_ref()).map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::Flag { prior: cur_val },
                    prior_rev: cur_rev,
                    emitted_rev: Some(ts.clone()),
                });
                op_events.push(CatalogEvent::with_batch(
                    ts,
                    undo_batch_id.clone(),
                    CatalogOp::SetFlag {
                        asset_id: canon_id,
                        flag: prior.unwrap_or(Flag::None),
                    },
                )?);
                restored_fields += 1;
            }
            PriorAssetFieldValue::ColorLabel { prior } => {
                let cur_val = ac
                    .and_then(|a| a.color_label.as_ref())
                    .and_then(|r| r.value.clone());
                let cur_rev = ac
                    .and_then(|a| a.color_label.as_ref())
                    .map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::ColorLabel { prior: cur_val },
                    prior_rev: cur_rev,
                    emitted_rev: Some(ts.clone()),
                });
                op_events.push(CatalogEvent::with_batch(
                    ts,
                    undo_batch_id.clone(),
                    CatalogOp::SetColorLabel {
                        asset_id: canon_id,
                        label: prior.clone(),
                    },
                )?);
                restored_fields += 1;
            }
            PriorAssetFieldValue::Title { prior } => {
                let cur_val = ac
                    .and_then(|a| a.title.as_ref())
                    .and_then(|r| r.value.clone());
                let cur_rev = ac.and_then(|a| a.title.as_ref()).map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::Title { prior: cur_val },
                    prior_rev: cur_rev,
                    emitted_rev: Some(ts.clone()),
                });
                op_events.push(CatalogEvent::with_batch(
                    ts,
                    undo_batch_id.clone(),
                    CatalogOp::SetTitle {
                        asset_id: canon_id,
                        title: prior.clone(),
                    },
                )?);
                restored_fields += 1;
            }
            PriorAssetFieldValue::Description { prior } => {
                let cur_val = ac
                    .and_then(|a| a.description.as_ref())
                    .and_then(|r| r.value.clone());
                let cur_rev = ac
                    .and_then(|a| a.description.as_ref())
                    .map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::Description { prior: cur_val },
                    prior_rev: cur_rev,
                    emitted_rev: Some(ts.clone()),
                });
                op_events.push(CatalogEvent::with_batch(
                    ts,
                    undo_batch_id.clone(),
                    CatalogOp::SetDescription {
                        asset_id: canon_id,
                        description: prior.clone(),
                    },
                )?);
                restored_fields += 1;
            }
            PriorAssetFieldValue::Tag { tag, prior_present } => {
                let cur_reg = ac.and_then(|a| a.tags.get(tag));
                let cur_present = cur_reg.is_some_and(|r| r.value);
                let cur_rev = cur_reg.map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::Tag {
                        tag: tag.clone(),
                        prior_present: cur_present,
                    },
                    prior_rev: cur_rev,
                    emitted_rev: Some(ts.clone()),
                });
                let op = if *prior_present {
                    CatalogOp::AddTag {
                        asset_id: canon_id,
                        tag: tag.clone(),
                    }
                } else {
                    CatalogOp::RemoveTag {
                        asset_id: canon_id,
                        tag: tag.clone(),
                    }
                };
                op_events.push(CatalogEvent::with_batch(ts, undo_batch_id.clone(), op)?);
                restored_fields += 1;
            }
            PriorAssetFieldValue::TypedTag {
                key: tk,
                prior_active,
                prior_rejected,
                touched_human,
                touched_auto,
            } => {
                let tc = ac.and_then(|a| a.typed_tags.get(tk));
                let (cur_active, cur_rejected) = tc.map_or((None, None), |c| c.resolve(tk));
                let cur_rev = tc.and_then(|c| {
                    [
                        c.auto_reg.as_ref().map(|r| &r.ts),
                        c.human_reg.as_ref().map(|r| &r.ts),
                    ]
                    .into_iter()
                    .flatten()
                    .max()
                    .cloned()
                });
                let mut undo_touched_human = false;
                let mut undo_touched_auto = false;
                let mut last_ts = None;

                if let Some(entry) = prior_active {
                    match &entry.provenance {
                        TagProvenance::Human { .. } => {
                            let ts = clock.tick(now_ms);
                            last_ts = Some(ts.clone());
                            undo_touched_human = true;
                            op_events.push(CatalogEvent::with_batch(
                                ts,
                                undo_batch_id.clone(),
                                CatalogOp::SetTypedTag {
                                    asset_id: canon_id,
                                    key: tk.clone(),
                                    value: Some(entry.value.clone()),
                                    provenance: entry.provenance.clone(),
                                },
                            )?);
                        }
                        TagProvenance::Auto { .. } => {
                            let need_remove = *touched_human
                                || (conflict_policy == ConflictPolicy::Force
                                    && (cur_rejected.is_some()
                                        || cur_active.as_ref().is_some_and(|e| {
                                            matches!(e.provenance, TagProvenance::Human { .. })
                                        })));
                            if need_remove {
                                let ts_rm = clock.tick(now_ms);
                                undo_touched_human = true;
                                op_events.push(CatalogEvent::with_batch(
                                    ts_rm,
                                    undo_batch_id.clone(),
                                    CatalogOp::EditTypedTagProvenance {
                                        asset_id: canon_id,
                                        key: tk.clone(),
                                        action: TypedTagProvenanceAction::Remove,
                                    },
                                )?);
                            }
                            let ts = clock.tick(now_ms);
                            last_ts = Some(ts.clone());
                            undo_touched_auto = true;
                            op_events.push(CatalogEvent::with_batch(
                                ts,
                                undo_batch_id.clone(),
                                CatalogOp::SetTypedTag {
                                    asset_id: canon_id,
                                    key: tk.clone(),
                                    value: Some(entry.value.clone()),
                                    provenance: entry.provenance.clone(),
                                },
                            )?);
                        }
                        TagProvenance::Rejected { .. } => {}
                    }
                } else if let Some(rej) = prior_rejected {
                    let ts = clock.tick(now_ms);
                    last_ts = Some(ts.clone());
                    undo_touched_human = true;
                    op_events.push(CatalogEvent::with_batch(
                        ts,
                        undo_batch_id.clone(),
                        CatalogOp::SetTypedTag {
                            asset_id: canon_id,
                            key: tk.clone(),
                            value: None,
                            provenance: rej.as_ref().clone(),
                        },
                    )?);
                } else {
                    let need_remove = *touched_human
                        || (conflict_policy == ConflictPolicy::Force
                            && (cur_rejected.is_some()
                                || cur_active.as_ref().is_some_and(|e| {
                                    matches!(e.provenance, TagProvenance::Human { .. })
                                })));
                    if need_remove {
                        let ts = clock.tick(now_ms);
                        last_ts = Some(ts.clone());
                        undo_touched_human = true;
                        op_events.push(CatalogEvent::with_batch(
                            ts,
                            undo_batch_id.clone(),
                            CatalogOp::EditTypedTagProvenance {
                                asset_id: canon_id,
                                key: tk.clone(),
                                action: TypedTagProvenanceAction::Remove,
                            },
                        )?);
                    }
                    if *touched_auto {
                        let ts = clock.tick(now_ms);
                        last_ts = Some(ts.clone());
                        undo_touched_auto = true;
                        op_events.push(CatalogEvent::with_batch(
                            ts,
                            undo_batch_id.clone(),
                            CatalogOp::SetTypedTag {
                                asset_id: canon_id,
                                key: tk.clone(),
                                value: None,
                                provenance: TagProvenance::Auto {
                                    model: "mudroom-undo".to_owned(),
                                    model_version: "1".to_owned(),
                                    confidence: 0.0,
                                },
                            },
                        )?);
                    }
                }

                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::TypedTag {
                        key: tk.clone(),
                        prior_active: cur_active.map(Box::new),
                        prior_rejected: cur_rejected.map(Box::new),
                        touched_human: undo_touched_human,
                        touched_auto: undo_touched_auto,
                    },
                    prior_rev: cur_rev,
                    emitted_rev: last_ts,
                });
                restored_fields += 1;
            }
            PriorAssetFieldValue::CollectionItem {
                collection_id,
                variant_id,
                prior_order_key,
            } => {
                let norm_item = VariantRef {
                    asset_id: canon_id,
                    variant_id: variant_id.clone(),
                };
                let cur_reg = state
                    .collections
                    .get(collection_id)
                    .and_then(|c| c.items.get(&norm_item));
                let cur_order_key = cur_reg.and_then(|r| r.value.as_ref().map(|st| st.order_key));
                let cur_rev = cur_reg.map(|r| r.ts.clone());
                let ts = clock.tick(now_ms);
                undo_prior_asset_fields.push(BatchPriorAssetField {
                    asset_id: canon_id,
                    value: PriorAssetFieldValue::CollectionItem {
                        collection_id: collection_id.clone(),
                        variant_id: variant_id.clone(),
                        prior_order_key: cur_order_key,
                    },
                    prior_rev: cur_rev,
                    emitted_rev: Some(ts.clone()),
                });
                let op = match prior_order_key {
                    Some(order_key) => CatalogOp::AddCollectionItem {
                        collection_id: collection_id.clone(),
                        item: norm_item,
                        order_key: *order_key,
                    },
                    None => CatalogOp::RemoveCollectionItem {
                        collection_id: collection_id.clone(),
                        item: norm_item,
                    },
                };
                op_events.push(CatalogEvent::with_batch(ts, undo_batch_id.clone(), op)?);
                restored_fields += 1;
            }
        }
    }

    for pc in &meta.prior_collections {
        let key = TargetRegisterKey::Collection {
            collection_id: pc.collection_id.clone(),
        };
        if conflict_reg_set.contains(&key) && conflict_policy == ConflictPolicy::Skip {
            register_skipped.push(key);
            continue;
        }
        let cc = state.collections.get(&pc.collection_id);
        let cur_prior = state.get_collection(&pc.collection_id).map(|c| {
            let sq = match &c.kind {
                CollectionKind::Smart { query } => Some(query.clone()),
                _ => None,
            };
            PriorCollectionState {
                name: c.name,
                parent_id: c.parent_id,
                role: c.role,
                sort_order: c.sort_order,
                smart_query: sq,
            }
        });
        let cur_rev = cc.and_then(|c| {
            [
                c.active.as_ref().map(|r| &r.ts),
                c.name.as_ref().map(|r| &r.ts),
                c.parent_id.as_ref().map(|r| &r.ts),
                c.role.as_ref().map(|r| &r.ts),
                c.sort_order.as_ref().map(|r| &r.ts),
                c.smart_query.as_ref().map(|r| &r.ts),
            ]
            .into_iter()
            .flatten()
            .max()
            .cloned()
        });
        let ts = clock.tick(now_ms);
        undo_prior_collections.push(BatchPriorCollection {
            collection_id: pc.collection_id.clone(),
            prior: cur_prior,
            prior_rev: cur_rev,
            emitted_rev: Some(ts.clone()),
        });
        let op = match &pc.prior {
            Some(prev) => CatalogOp::UpsertCollection {
                id: pc.collection_id.clone(),
                name: prev.name.clone(),
                parent_id: prev.parent_id.clone(),
                role: prev.role,
                sort_order: prev.sort_order,
                smart_query: prev.smart_query.clone(),
            },
            None => CatalogOp::RemoveCollection {
                id: pc.collection_id.clone(),
            },
        };
        op_events.push(CatalogEvent::with_batch(ts, undo_batch_id.clone(), op)?);
        restored_fields += 1;
    }

    for pw in &meta.prior_workspace_docs {
        let key = TargetRegisterKey::WorkspaceDoc {
            namespace: pw.namespace.clone(),
            doc_id: pw.doc_id.clone(),
        };
        if conflict_reg_set.contains(&key) && conflict_policy == ConflictPolicy::Skip {
            register_skipped.push(key);
            continue;
        }
        let wk = WorkspaceDocKey {
            namespace: pw.namespace.clone(),
            doc_id: pw.doc_id.clone(),
        };
        let cur_doc = state
            .get_workspace_doc(&pw.namespace, &pw.doc_id)
            .map(|(d, _)| d);
        let cur_rev = state.workspace_docs.get(&wk).and_then(|wd| {
            [
                wd.active.as_ref().map(|r| &r.ts),
                wd.doc.as_ref().map(|r| &r.ts),
            ]
            .into_iter()
            .flatten()
            .max()
            .cloned()
        });
        let ts = clock.tick(now_ms);
        undo_prior_workspace_docs.push(BatchPriorWorkspaceDoc {
            namespace: pw.namespace.clone(),
            doc_id: pw.doc_id.clone(),
            prior: cur_doc,
            prior_rev: cur_rev,
            emitted_rev: Some(ts.clone()),
        });
        let op = match &pw.prior {
            Some(doc) => CatalogOp::UpsertWorkspaceDoc {
                namespace: doc.namespace.clone(),
                doc_id: doc.doc_id.clone(),
                schema_version: doc.schema_version,
                payload_json: doc.payload_json.clone(),
            },
            None => CatalogOp::RemoveWorkspaceDoc {
                namespace: pw.namespace.clone(),
                doc_id: pw.doc_id.clone(),
            },
        };
        op_events.push(CatalogEvent::with_batch(ts, undo_batch_id.clone(), op)?);
        restored_fields += 1;
    }

    let meta_ts = clock.tick(now_ms);
    let mut events = Vec::with_capacity(op_events.len() + 1);
    let undo_meta = BatchMeta {
        batch_id: undo_batch_id.clone(),
        actor_id,
        created_wall_ms: now_ms,
        command: format!("mud edit undo-batch {batch_id}"),
        query: meta.query.clone(),
        target_variant: meta.target_variant.clone(),
        reverted_batch_id: Some(batch_id.clone()),
        target_count: op_events.len(),
        prior_variants: undo_prior_variants,
        prior_asset_fields: undo_prior_asset_fields,
        prior_collections: undo_prior_collections,
        prior_workspace_docs: undo_prior_workspace_docs,
        proposal_id: None,
    };
    events.push(CatalogEvent::with_batch(
        meta_ts,
        undo_batch_id.clone(),
        CatalogOp::RecordBatchMeta { meta: undo_meta },
    )?);
    events.extend(op_events);

    state.apply_events(&events)?;

    Ok((
        events,
        UndoBatchReport {
            reverted_batch_id: batch_id.clone(),
            undo_batch_id,
            restored_variants,
            removed_variants,
            conflicts: variant_conflicts,
            skipped,
            restored_fields,
            reverted_proposal_id: meta.proposal_id,
            register_conflicts,
            register_skipped,
        },
    ))
}

/// Renders a PNG contact sheet for the provided `(asset, variant)` frames using `libimg_ops::compose_contact_sheet`.
pub fn render_contact_sheet_png(
    frames: &[DecodedLinearFrame],
    columns: u32,
    cell_px: u32,
    budget: &ResourceBudget,
) -> Result<Vec<u8>> {
    if frames.is_empty() {
        return Err(CatalogError::invalid_field(
            "contact_sheet",
            "at least one frame is required",
        ));
    }
    let decoded: Vec<DecodedImage> = frames
        .iter()
        .map(DecodedLinearFrame::to_decoded_srgb_rgba8)
        .collect::<Result<Vec<_>>>()?;

    let items: Vec<ContactSheetItem<'_>> = decoded
        .iter()
        .enumerate()
        .map(|(i, img)| ContactSheetItem {
            frame_index: (i + 1) as u32,
            spec: &img.spec,
            data: &img.data,
            mode: ContactSheetCellMode::Fit,
        })
        .collect();

    let spec = ContactSheetSpec {
        columns: columns.max(1),
        cell_width: cell_px.max(32),
        cell_height: cell_px.max(32),
        draw_frame_indices: true,
        ..Default::default()
    };
    let sheet = compose_contact_sheet(&items, &spec, budget)
        .map_err(|e| CatalogError::Io(format!("compose_contact_sheet: {e}")))?;
    libimg_codec::encode_png(&sheet.spec, &sheet.data)
        .map_err(|e| CatalogError::Io(format!("encode contact sheet PNG: {e}")))
}

/// Fits a 6-stage [`StyleProfile`] and its Stage 4b residual [`CubeLut`] from aligned `(source, target)` file pairs.
pub fn fit_style_from_file_pairs(
    pairs: &[(PathBuf, PathBuf)],
    profile_id: &str,
    budget: &ResourceBudget,
) -> Result<(StyleProfile, CubeLut)> {
    if pairs.is_empty() || pairs.len() > 64 {
        return Err(CatalogError::invalid_field(
            "pairs",
            "must supply 1..=64 (raw, target) pairs",
        ));
    }
    let mut raw_imgs = Vec::with_capacity(pairs.len());
    let mut tgt_imgs = Vec::with_capacity(pairs.len());
    for (raw_p, tgt_p) in pairs {
        let raw_f = decode_path_to_linear(raw_p, budget, false)?;
        let tgt_f = decode_path_to_linear(tgt_p, budget, false)?;
        if raw_f.width != tgt_f.width || raw_f.height != tgt_f.height {
            return Err(CatalogError::invalid_field(
                "pairs",
                format!(
                    "aligned pair dimensions mismatch: {}x{} vs {}x{}",
                    raw_f.width, raw_f.height, tgt_f.width, tgt_f.height
                ),
            ));
        }
        raw_imgs.push(raw_f);
        tgt_imgs.push(tgt_f);
    }
    let aligned: Vec<AlignedImagePair<'_>> = raw_imgs
        .iter()
        .zip(tgt_imgs.iter())
        .map(|(r, t)| AlignedImagePair {
            width: r.width,
            height: r.height,
            source_linear: &r.rgba_f32,
            target: &t.rgba_f32,
            target_color_space: LutColorSpace::LinearSrgb,
        })
        .collect();
    let fitted = fit_look_from_pairs(&aligned, &libimg_ops::LookFitOptions::default(), budget)
        .map_err(|e| CatalogError::Io(format!("fit_look_from_pairs: {e}")))?;
    let mut profile = StyleProfile::from_fitted_look(
        &fitted,
        HighlightRecoveryParams {
            mode: libimg_raw::HighlightRecoveryMode::Lch,
            threshold: 0.98,
            strength: 1.0,
        },
        AdaptiveApplyMode::Static,
    );
    profile.name = Some(profile_id.to_owned());
    Ok((profile, fitted.residual_lut))
}

/// Convenience helper checking `ImageSpec::new` pixel format invariants.
pub fn frame_spec_rgba8(width: u32, height: u32) -> Result<ImageSpec> {
    ImageSpec::new(width, height, PixelFormat::RGBA8)
        .map_err(|e| CatalogError::Io(format!("frame_spec_rgba8: {e}")))
}

/// Parses a `StyleProfile` from JSON or TOML text.
pub fn parse_style_profile_str(raw: &str, is_json: bool) -> Result<StyleProfile> {
    if is_json {
        serde_json::from_str(raw).map_err(Into::into)
    } else {
        StyleProfile::from_toml_str(raw)
            .map_err(|e| CatalogError::invalid_field("style_profile", e.to_string()))
    }
}

/// Serializes a `StyleProfile` to canonical TOML text.
pub fn serialize_style_profile_toml(profile: &StyleProfile) -> Result<String> {
    profile
        .to_toml_string()
        .map_err(|e| CatalogError::Io(format!("serialize StyleProfile TOML: {e}")))
}

/// Parses a `.cube` 1D/3D LUT from UTF-8 text.
pub fn parse_cube_lut_str(raw: &str, budget: &ResourceBudget) -> Result<CubeLut> {
    libimg_ops::parse_cube_lut(raw.as_bytes(), budget)
        .map_err(|e| CatalogError::invalid_field("cube_lut", e.to_string()))
}

/// Computes lowercase hex BLAKE3 digest for `bytes`.
pub fn hash_blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

impl crate::library::LibraryStore {
    /// Commits an [`EditPlan`] into `LibraryStore` atomically (`O(Δ)` SQLite update).
    pub fn commit_edit_plan(
        &self,
        now_ms: i64,
        plan: &EditPlan,
        query: Option<String>,
    ) -> Result<BatchEditReport> {
        let mut state = self.load_state()?;
        let (mut clock, _) = self.next_clock()?;
        let (events, report) = commit_edit_plan(&mut state, &mut clock, now_ms, plan, query)?;
        self.append_events(&events)?;
        Ok(report)
    }

    /// Atomically reverts `batch_id` via compensating CRDT events.
    pub fn undo_edit_batch(
        &self,
        now_ms: i64,
        batch_id: &BatchId,
        conflict_policy: ConflictPolicy,
    ) -> Result<UndoBatchReport> {
        let mut state = self.load_state()?;
        let events_log = self.pull_events_since(&Default::default())?;
        let (mut clock, _) = self.next_clock()?;
        let (events, report) = undo_batch(
            &mut state,
            &events_log,
            &mut clock,
            now_ms,
            batch_id,
            conflict_policy,
        )?;
        self.append_events(&events)?;
        if let Some(ref pid) = report.reverted_proposal_id {
            self.mark_proposal_reverted(
                pid,
                &report.reverted_batch_id,
                &report.undo_batch_id,
                now_ms,
            )?;
        }
        Ok(report)
    }
}
