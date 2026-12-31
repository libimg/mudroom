use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use base64::Engine as _;
use libimg_codec::{
    DecodedImage, JpegEncodeOptions, decode_auto, embed_jpeg_icc, encode_jpeg_with_options,
    encode_png, encode_webp,
};
#[cfg(not(target_arch = "wasm32"))]
use libimg_codec::{JpegScale, JpegScaledDecodeOptions, decode_jpeg_scaled};
use libimg_core::{
    BitDepth, ChannelLayout, Cicp, ColorInfo, ImageSpec, PixelFormat, Primaries, ResourceBudget,
    SampleType,
};
use serde::{Deserialize, Serialize};

use crate::catalog::CatalogAssetRow;

/// Default thumbnail cell width in logical pixels for [`ContactSheetGridState`].
pub const DEFAULT_GRID_CELL_PX: f32 = 168.0;
pub const MIN_GRID_CELL_PX: f32 = 72.0;
pub const MAX_GRID_CELL_PX: f32 = 440.0;
pub const DEFAULT_DWELL_ESCALATE_MS: u64 = 120;
pub const DEFAULT_PREVIEW_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;
pub const DEFAULT_PREVIEW_CACHE_MAX_ENTRIES: usize = 512;

/// Resolution tier in Mudroom's lazy media preview ladder.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PreviewTier {
    /// Tier 0 (`< 1 ms`): embedded JPEG APP1/IFD preview or fast DCT-scaled ~384 px thumb.
    #[default]
    EmbeddedThumb,
    /// Tier 1: ~1280 px screen-fit preview.
    ScreenPreview1280,
    /// Tier 2: ~2560 px high-resolution inspection preview.
    HighRes2560,
    /// Full original decode (1:1 / 2:1 pixel inspection).
    FullDecode,
}

impl PreviewTier {
    pub const ALL: [Self; 4] = [
        Self::EmbeddedThumb,
        Self::ScreenPreview1280,
        Self::HighRes2560,
        Self::FullDecode,
    ];

    /// Target long-edge dimension in pixels (`None` for unscaled full decode).
    pub const fn max_edge(self) -> Option<u32> {
        match self {
            Self::EmbeddedThumb => Some(384),
            Self::ScreenPreview1280 => Some(1280),
            Self::HighRes2560 => Some(2560),
            Self::FullDecode => None,
        }
    }

    /// URL path segment under `/api/media/{segment}/:id`.
    pub const fn route_segment(self) -> &'static str {
        match self {
            Self::EmbeddedThumb => "thumb",
            Self::ScreenPreview1280 => "preview",
            Self::HighRes2560 | Self::FullDecode => "full",
        }
    }

    /// Canonical query parameter value (`?tier=...`).
    pub const fn query_param(self) -> &'static str {
        match self {
            Self::EmbeddedThumb => "embedded",
            Self::ScreenPreview1280 => "preview",
            Self::HighRes2560 => "highres",
            Self::FullDecode => "full",
        }
    }

    pub fn from_query_param(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "embedded" | "thumb" | "tier0" | "384" | "512" => Some(Self::EmbeddedThumb),
            "preview" | "screen" | "tier1" | "1280" => Some(Self::ScreenPreview1280),
            "highres" | "high_res" | "tier2" | "2048" | "2560" => Some(Self::HighRes2560),
            "full" | "original" | "roi" => Some(Self::FullDecode),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::EmbeddedThumb => "Thumb",
            Self::ScreenPreview1280 => "1280px",
            Self::HighRes2560 => "2560px",
            Self::FullDecode => "1:1 Full",
        }
    }

    pub const fn next_higher(self) -> Option<Self> {
        match self {
            Self::EmbeddedThumb => Some(Self::ScreenPreview1280),
            Self::ScreenPreview1280 => Some(Self::HighRes2560),
            Self::HighRes2560 => Some(Self::FullDecode),
            Self::FullDecode => None,
        }
    }
}

/// Host context owning an instance of the shared [`ContactSheetGridState`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactSheetHostMode {
    IoIngest,
    IoCull,
    #[default]
    Catalog,
}

/// Culling workflow behavior inside `ContactSheetGridState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CullMode {
    /// Browser mode: `1..5`/`P`/`U`/`X`/`6..9` still work without auto-advancing.
    #[default]
    Standard,
    /// Photo-Mechanic-style culling: rating/flag/color hotkeys auto-advance `active_idx`.
    AutoAdvance,
    /// Read-only browse mode (culling hotkeys ignored).
    ReadOnly,
}

/// Directional navigation input for grid keyboard routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDirection {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

/// Logical key event consumed by [`ContactSheetGridState::handle_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridKeyEvent {
    pub kind: GridKeyKind,
    pub shift: bool,
    pub ctrl_cmd: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridKeyKind {
    Nav(NavDirection),
    Space,
    Enter,
    Escape,
    KeyG,
    KeyC,
    KeyP,
    KeyU,
    KeyX,
    KeyA,
    Digit(u8),
}

/// Synchronous `0 ms` command emitted by [`ContactSheetGridState::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridCommand {
    None,
    SelectionChanged,
    ToggleLoupe {
        asset_id: String,
    },
    OpenCompare {
        left_id: String,
        right_id: Option<String>,
    },
    SetRating {
        asset_ids: Vec<String>,
        rating: i8,
    },
    SetFlag {
        asset_ids: Vec<String>,
        flag: &'static str,
    },
    SetColorLabel {
        asset_ids: Vec<String>,
        color_label: Option<&'static str>,
    },
}

/// Pure, `wasm32`-clean state for the shared `ContactSheetGrid` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContactSheetGridState {
    pub grid_cell_px: f32,
    pub zoom: f32,
    pub active_idx: Option<usize>,
    pub selected_ids: BTreeSet<String>,
    pub range_anchor_idx: Option<usize>,
    pub cull_mode: CullMode,
    pub host_mode: ContactSheetHostMode,
    pub allow_manual_reorder: bool,
    pub show_filenames: bool,
    pub show_replica_dot: bool,
    pub scroll_to_active_pending: bool,
    pub scroll_epoch: u64,
    pub loupe_open: bool,
    pub compare_open: bool,
}

impl Default for ContactSheetGridState {
    fn default() -> Self {
        Self {
            grid_cell_px: DEFAULT_GRID_CELL_PX,
            zoom: 1.0,
            active_idx: None,
            selected_ids: BTreeSet::new(),
            range_anchor_idx: None,
            cull_mode: CullMode::Standard,
            host_mode: ContactSheetHostMode::Catalog,
            allow_manual_reorder: false,
            show_filenames: true,
            show_replica_dot: true,
            scroll_to_active_pending: false,
            scroll_epoch: 0,
            loupe_open: false,
            compare_open: false,
        }
    }
}

impl ContactSheetGridState {
    pub fn set_grid_cell_px(&mut self, px: f32) {
        if px.is_finite() {
            self.grid_cell_px = px.clamp(MIN_GRID_CELL_PX, MAX_GRID_CELL_PX);
        }
    }

    pub fn set_zoom(&mut self, zoom: f32) {
        if zoom.is_finite() {
            self.zoom = zoom.clamp(0.5, 2.5);
        }
    }

    pub fn effective_cell_px(&self) -> f32 {
        (self.grid_cell_px * self.zoom).clamp(MIN_GRID_CELL_PX, MAX_GRID_CELL_PX)
    }

    pub fn column_count(&self, available_width: f32, gap: f32) -> usize {
        if !available_width.is_finite() || available_width <= 0.0 {
            return 1;
        }
        let cell = self.effective_cell_px();
        let g = gap.max(0.0);
        let cols = ((available_width + g) / (cell + g)).floor();
        (cols as isize).max(1) as usize
    }

    /// Reconciles selection indices/IDs after a search result or filter change.
    pub fn sync_items(&mut self, item_ids: &[String]) {
        if item_ids.is_empty() {
            self.active_idx = None;
            self.range_anchor_idx = None;
            self.selected_ids.clear();
            return;
        }
        let present: BTreeSet<&str> = item_ids.iter().map(String::as_str).collect();
        self.selected_ids.retain(|id| present.contains(id.as_str()));
        if let Some(idx) = self.active_idx {
            if idx >= item_ids.len() {
                self.active_idx = Some(item_ids.len() - 1);
            }
        } else if let Some(first_selected) = self.selected_ids.iter().next() {
            self.active_idx = item_ids.iter().position(|id| id == first_selected);
        }
        if let Some(anchor) = self.range_anchor_idx
            && anchor >= item_ids.len()
        {
            self.range_anchor_idx = self.active_idx;
        }
    }

    pub fn active_id<'a>(&self, item_ids: &'a [String]) -> Option<&'a str> {
        self.active_idx
            .and_then(|idx| item_ids.get(idx))
            .map(String::as_str)
    }

    /// Applies single click, `Shift+Click` range selection, or `Ctrl/Cmd+Click` multi-select.
    pub fn select_click(&mut self, idx: usize, item_ids: &[String], shift: bool, ctrl_cmd: bool) {
        let Some(clicked_id) = item_ids.get(idx) else {
            return;
        };
        if shift {
            let anchor = self.range_anchor_idx.or(self.active_idx).unwrap_or(idx);
            let anchor = anchor.min(item_ids.len() - 1);
            let (lo, hi) = if anchor <= idx {
                (anchor, idx)
            } else {
                (idx, anchor)
            };
            if !ctrl_cmd {
                self.selected_ids.clear();
            }
            for id in &item_ids[lo..=hi] {
                self.selected_ids.insert(id.clone());
            }
            self.active_idx = Some(idx);
            if self.range_anchor_idx.is_none() {
                self.range_anchor_idx = Some(anchor);
            }
        } else if ctrl_cmd {
            if !self.selected_ids.remove(clicked_id) {
                self.selected_ids.insert(clicked_id.clone());
            }
            self.active_idx = Some(idx);
            self.range_anchor_idx = Some(idx);
        } else {
            self.selected_ids.clear();
            self.selected_ids.insert(clicked_id.clone());
            self.active_idx = Some(idx);
            self.range_anchor_idx = Some(idx);
        }
    }

    pub fn select_all(&mut self, item_ids: &[String]) {
        self.selected_ids = item_ids.iter().cloned().collect();
        if self.active_idx.is_none() && !item_ids.is_empty() {
            self.active_idx = Some(0);
            self.range_anchor_idx = Some(0);
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected_ids.clear();
        self.active_idx = None;
        self.range_anchor_idx = None;
    }

    /// Moves `active_idx` across the grid (`Left`/`Right`/`Up`/`Down`/`Home`/`End`).
    pub fn navigate(
        &mut self,
        dir: NavDirection,
        cols: usize,
        item_ids: &[String],
        shift: bool,
    ) -> bool {
        if item_ids.is_empty() {
            return false;
        }
        let cols = cols.max(1);
        let len = item_ids.len();
        let cur = self.active_idx.unwrap_or(0).min(len - 1);
        let next = match dir {
            NavDirection::Left => cur.saturating_sub(1),
            NavDirection::Right => (cur + 1).min(len - 1),
            NavDirection::Up => cur.saturating_sub(cols),
            NavDirection::Down => cur.saturating_add(cols).min(len - 1),
            NavDirection::Home => 0,
            NavDirection::End => len - 1,
        };
        let changed = self.active_idx != Some(next) || self.selected_ids.is_empty();
        self.select_click(next, item_ids, shift, false);
        self.scroll_to_active_pending = true;
        changed
    }

    /// Target asset IDs affected by a batch cull action (`selected_ids`, or `active_idx` fallback).
    pub fn target_asset_ids(&self, item_ids: &[String]) -> Vec<String> {
        if !self.selected_ids.is_empty() {
            return item_ids
                .iter()
                .filter(|id| self.selected_ids.contains(id.as_str()))
                .cloned()
                .collect();
        }
        self.active_id(item_ids)
            .map(|id| vec![id.to_owned()])
            .unwrap_or_default()
    }

    fn maybe_auto_advance(&mut self, item_ids: &[String]) {
        if self.cull_mode == CullMode::AutoAdvance && !item_ids.is_empty() {
            let cur = self.active_idx.unwrap_or(0);
            if cur + 1 < item_ids.len() {
                self.select_click(cur + 1, item_ids, false, false);
                self.scroll_to_active_pending = true;
            }
        }
    }

    /// Processes a keyboard shortcut and returns a synchronous [`GridCommand`].
    pub fn handle_key(
        &mut self,
        key: GridKeyEvent,
        cols: usize,
        item_ids: &[String],
    ) -> GridCommand {
        match key.kind {
            GridKeyKind::Nav(dir) => {
                if self.navigate(dir, cols, item_ids, key.shift) {
                    GridCommand::SelectionChanged
                } else {
                    GridCommand::None
                }
            }
            GridKeyKind::KeyA if key.ctrl_cmd => {
                self.select_all(item_ids);
                GridCommand::SelectionChanged
            }
            GridKeyKind::Space | GridKeyKind::Enter => {
                if let Some(id) = self
                    .active_id(item_ids)
                    .map(str::to_owned)
                    .or_else(|| item_ids.first().cloned())
                {
                    if self.active_idx.is_none() && !item_ids.is_empty() {
                        self.select_click(0, item_ids, false, false);
                    }
                    self.loupe_open = !self.loupe_open;
                    self.compare_open = false;
                    GridCommand::ToggleLoupe { asset_id: id }
                } else {
                    GridCommand::None
                }
            }
            GridKeyKind::Escape | GridKeyKind::KeyG => {
                self.loupe_open = false;
                self.compare_open = false;
                self.scroll_to_active_pending = true;
                GridCommand::None
            }
            GridKeyKind::KeyC if !key.ctrl_cmd => {
                let targets = self.target_asset_ids(item_ids);
                if let Some(left) = targets.first().cloned() {
                    let right = targets.get(1).cloned().or_else(|| {
                        let idx = self.active_idx.unwrap_or(0);
                        item_ids.get(idx + 1).cloned()
                    });
                    self.compare_open = true;
                    self.loupe_open = false;
                    GridCommand::OpenCompare {
                        left_id: left,
                        right_id: right,
                    }
                } else {
                    GridCommand::None
                }
            }
            GridKeyKind::KeyP if self.cull_mode != CullMode::ReadOnly && !key.ctrl_cmd => {
                let ids = self.target_asset_ids(item_ids);
                if ids.is_empty() {
                    return GridCommand::None;
                }
                self.maybe_auto_advance(item_ids);
                GridCommand::SetFlag {
                    asset_ids: ids,
                    flag: "pick",
                }
            }
            GridKeyKind::KeyU if self.cull_mode != CullMode::ReadOnly && !key.ctrl_cmd => {
                let ids = self.target_asset_ids(item_ids);
                if ids.is_empty() {
                    return GridCommand::None;
                }
                self.maybe_auto_advance(item_ids);
                GridCommand::SetFlag {
                    asset_ids: ids,
                    flag: "none",
                }
            }
            GridKeyKind::KeyX if self.cull_mode != CullMode::ReadOnly && !key.ctrl_cmd => {
                let ids = self.target_asset_ids(item_ids);
                if ids.is_empty() {
                    return GridCommand::None;
                }
                self.maybe_auto_advance(item_ids);
                GridCommand::SetFlag {
                    asset_ids: ids,
                    flag: "reject",
                }
            }
            GridKeyKind::Digit(d) if self.cull_mode != CullMode::ReadOnly && !key.ctrl_cmd => {
                let ids = self.target_asset_ids(item_ids);
                if ids.is_empty() {
                    return GridCommand::None;
                }
                match d {
                    0..=5 if !key.shift => {
                        self.maybe_auto_advance(item_ids);
                        GridCommand::SetRating {
                            asset_ids: ids,
                            rating: d as i8,
                        }
                    }
                    0 if key.shift => {
                        self.maybe_auto_advance(item_ids);
                        GridCommand::SetColorLabel {
                            asset_ids: ids,
                            color_label: None,
                        }
                    }
                    6..=9 => {
                        let color = match (d, key.shift) {
                            (6, _) => Some("red"),
                            (7, _) => Some("yellow"),
                            (8, _) => Some("green"),
                            (9, true) => Some("purple"),
                            (9, false) => Some("blue"),
                            _ => None,
                        };
                        self.maybe_auto_advance(item_ids);
                        GridCommand::SetColorLabel {
                            asset_ids: ids,
                            color_label: color,
                        }
                    }
                    _ => GridCommand::None,
                }
            }
            _ => GridCommand::None,
        }
    }
}

/// Zoom mode for [`LoupeViewState`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoomMode {
    #[default]
    Fit,
    OneToOne,
    Custom(f32),
}

impl ZoomMode {
    pub fn label(self) -> String {
        match self {
            Self::Fit => "Fit".to_owned(),
            Self::OneToOne => "1:1".to_owned(),
            Self::Custom(z) => format!("{:.0}%", (z * 100.0).clamp(5.0, 800.0)),
        }
    }
}

/// Pure, `wasm32`-clean state for the shared `LoupeDetailView` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoupeViewState {
    pub asset_id: Option<String>,
    pub zoom_mode: ZoomMode,
    /// Normalized image-space pan center `(0.0..=1.0, 0.0..=1.0)`.
    pub pan_norm: [f32; 2],
    pub show_exif_overlay: bool,
    pub show_histogram: bool,
    pub show_clipping: bool,
    /// Monotonic frame epoch incremented on every asset switch to cancel stale decodes.
    pub frame_epoch: u64,
    pub current_tier: PreviewTier,
    pub dwell_escalate_ms: u64,
}

impl Default for LoupeViewState {
    fn default() -> Self {
        Self {
            asset_id: None,
            zoom_mode: ZoomMode::Fit,
            pan_norm: [0.5, 0.5],
            show_exif_overlay: true,
            show_histogram: true,
            show_clipping: false,
            frame_epoch: 1,
            current_tier: PreviewTier::EmbeddedThumb,
            dwell_escalate_ms: DEFAULT_DWELL_ESCALATE_MS,
        }
    }
}

impl LoupeViewState {
    /// Switches the active loupe asset and increments `frame_epoch` so stale decodes cancel.
    pub fn switch_asset(&mut self, asset_id: Option<String>) -> u64 {
        self.asset_id = asset_id;
        self.current_tier = PreviewTier::EmbeddedThumb;
        self.bump_epoch()
    }

    pub fn bump_epoch(&mut self) -> u64 {
        self.frame_epoch = self.frame_epoch.wrapping_add(1).max(1);
        self.frame_epoch
    }

    pub const fn is_epoch_current(&self, epoch: u64) -> bool {
        self.frame_epoch == epoch
    }

    pub fn toggle_fit_one_to_one(&mut self) {
        self.zoom_mode = match self.zoom_mode {
            ZoomMode::Fit => ZoomMode::OneToOne,
            ZoomMode::OneToOne | ZoomMode::Custom(_) => {
                self.pan_norm = [0.5, 0.5];
                ZoomMode::Fit
            }
        };
    }

    pub fn set_zoom_mode(&mut self, mode: ZoomMode) {
        self.zoom_mode = match mode {
            ZoomMode::Custom(z) if z.is_finite() => ZoomMode::Custom(z.clamp(0.1, 8.0)),
            ZoomMode::Custom(_) => ZoomMode::Fit,
            other => other,
        };
    }

    pub fn set_pan_norm(&mut self, pan: [f32; 2]) {
        let x = if pan[0].is_finite() {
            pan[0].clamp(0.0, 1.0)
        } else {
            self.pan_norm[0]
        };
        let y = if pan[1].is_finite() {
            pan[1].clamp(0.0, 1.0)
        } else {
            self.pan_norm[1]
        };
        self.pan_norm = [x, y];
    }

    /// Computes screen-space scale factor (display pixels per source pixel) for the current zoom.
    pub fn effective_scale(&self, viewport_w: f32, viewport_h: f32, img_w: f32, img_h: f32) -> f32 {
        if viewport_w <= 0.0 || viewport_h <= 0.0 || img_w <= 0.0 || img_h <= 0.0 {
            return 1.0;
        }
        let fit_scale = (viewport_w / img_w).min(viewport_h / img_h);
        match self.zoom_mode {
            ZoomMode::Fit => fit_scale,
            ZoomMode::OneToOne => 1.0,
            ZoomMode::Custom(z) => z.clamp(0.05, 8.0),
        }
    }

    /// Determines the target [`PreviewTier`] given current zoom mode and dwell elapsed time.
    pub fn desired_preview_tier(&self, elapsed_since_switch_ms: u64) -> PreviewTier {
        match self.zoom_mode {
            ZoomMode::OneToOne => {
                if elapsed_since_switch_ms >= self.dwell_escalate_ms {
                    PreviewTier::FullDecode
                } else {
                    PreviewTier::HighRes2560
                }
            }
            ZoomMode::Custom(z) if z >= 0.99 => {
                if elapsed_since_switch_ms >= self.dwell_escalate_ms {
                    PreviewTier::FullDecode
                } else {
                    PreviewTier::HighRes2560
                }
            }
            ZoomMode::Fit | ZoomMode::Custom(_) => {
                if elapsed_since_switch_ms >= self.dwell_escalate_ms {
                    PreviewTier::ScreenPreview1280
                } else {
                    PreviewTier::EmbeddedThumb
                }
            }
        }
    }
}

/// Comparison layout mode for [`CompareViewState`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareMode {
    #[default]
    SideBySide,
    SplitWipe(f32),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareSide {
    #[default]
    Left,
    Right,
}

/// Pure, `wasm32`-clean state for the shared `CompareView` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareViewState {
    pub left_asset_id: Option<String>,
    pub right_asset_id: Option<String>,
    pub mode: CompareMode,
    pub sync_pan_zoom: bool,
    pub left_viewport: LoupeViewState,
    pub right_viewport: LoupeViewState,
    pub active_side: CompareSide,
}

impl Default for CompareViewState {
    fn default() -> Self {
        Self {
            left_asset_id: None,
            right_asset_id: None,
            mode: CompareMode::SideBySide,
            sync_pan_zoom: true,
            left_viewport: LoupeViewState::default(),
            right_viewport: LoupeViewState::default(),
            active_side: CompareSide::Left,
        }
    }
}

impl CompareViewState {
    pub fn set_left(&mut self, asset_id: Option<String>) -> u64 {
        self.left_asset_id = asset_id.clone();
        self.left_viewport.switch_asset(asset_id)
    }

    pub fn set_right(&mut self, asset_id: Option<String>) -> u64 {
        self.right_asset_id = asset_id.clone();
        self.right_viewport.switch_asset(asset_id)
    }

    pub fn swap_sides(&mut self) {
        std::mem::swap(&mut self.left_asset_id, &mut self.right_asset_id);
        let l_epoch = self.left_viewport.switch_asset(self.left_asset_id.clone());
        let r_epoch = self
            .right_viewport
            .switch_asset(self.right_asset_id.clone());
        let _ = (l_epoch, r_epoch);
    }

    pub fn set_wipe_fraction(&mut self, fraction: f32) {
        let clamped = if fraction.is_finite() {
            fraction.clamp(0.05, 0.95)
        } else {
            0.5
        };
        self.mode = CompareMode::SplitWipe(clamped);
    }

    /// Synchronizes `zoom_mode` and `pan_norm` from the active pane to the peer pane when `sync_pan_zoom` is enabled.
    pub fn sync_from_active(&mut self) {
        if !self.sync_pan_zoom {
            return;
        }
        match self.active_side {
            CompareSide::Left => {
                self.right_viewport.zoom_mode = self.left_viewport.zoom_mode;
                self.right_viewport.pan_norm = self.left_viewport.pan_norm;
            }
            CompareSide::Right => {
                self.left_viewport.zoom_mode = self.right_viewport.zoom_mode;
                self.left_viewport.pan_norm = self.right_viewport.pan_norm;
            }
        }
    }
}

/// 256-bin RGB + Rec.709 Luma histogram computed from decoded RGBA8 pixels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgbHistogram {
    pub r: Vec<u32>,
    pub g: Vec<u32>,
    pub b: Vec<u32>,
    pub luma: Vec<u32>,
    pub peak: u32,
    pub sample_count: u64,
    pub shadow_clipped: u64,
    pub highlight_clipped: u64,
}

impl Default for RgbHistogram {
    fn default() -> Self {
        Self {
            r: vec![0; 256],
            g: vec![0; 256],
            b: vec![0; 256],
            luma: vec![0; 256],
            peak: 0,
            sample_count: 0,
            shadow_clipped: 0,
            highlight_clipped: 0,
        }
    }
}

impl RgbHistogram {
    /// Computes an RGB + Rec.709 Luma histogram from RGBA8 pixel data (sub-sampled cleanly for huge images).
    pub fn from_rgba8(rgba: &[u8]) -> Self {
        let mut hist = Self::default();
        let px_count = rgba.len() / 4;
        if px_count == 0 {
            return hist;
        }
        let step = (px_count / 250_000).max(1);
        let mut idx = 0usize;
        while idx < px_count {
            let base = idx * 4;
            let r = rgba[base];
            let g = rgba[base + 1];
            let b = rgba[base + 2];
            let l = ((54u32 * r as u32 + 183u32 * g as u32 + 19u32 * b as u32) >> 8).min(255);
            hist.r[r as usize] += 1;
            hist.g[g as usize] += 1;
            hist.b[b as usize] += 1;
            hist.luma[l as usize] += 1;
            hist.sample_count += 1;
            if r == 0 && g == 0 && b == 0 {
                hist.shadow_clipped += 1;
            }
            if r == 255 && g == 255 && b == 255 {
                hist.highlight_clipped += 1;
            }
            idx += step;
        }
        for i in 0..256 {
            hist.peak = hist
                .peak
                .max(hist.r[i])
                .max(hist.g[i])
                .max(hist.b[i])
                .max(hist.luma[i]);
        }
        hist
    }
}

/// Decoded RGBA8 preview payload returned by `TransportUiBackend::fetch_media_preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPreviewImage {
    pub asset_id: String,
    pub tier: PreviewTier,
    pub frame_epoch: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub from_surrogate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_space: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icc_profile: Option<Vec<u8>>,
    pub histogram: RgbHistogram,
}

/// Result status emitted by `BackendEvent::MediaPreviewReady`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaPreviewStatus {
    Ready(Box<MediaPreviewImage>),
    OfflinePlaceholder {
        asset_id: String,
        tier: PreviewTier,
        frame_epoch: u64,
        offline_locations: Vec<String>,
        message: String,
    },
    Superseded {
        asset_id: String,
        tier: PreviewTier,
        frame_epoch: u64,
    },
}

/// Compact EXIF overlay pill metadata displayed on `LoupeDetailView` & `CompareView`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaExifPill {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutter_speed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aperture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focal_length: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_space: Option<String>,
}

/// Full asset detail payload returned by `TransportUiBackend::fetch_asset_detail`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetDetailSnapshot {
    pub asset: CatalogAssetRow,
    pub available_tiers: Vec<PreviewTier>,
    pub has_online_original: bool,
    pub has_surrogate_preview: bool,
    pub offline_locations: Vec<String>,
    pub exif: MediaExifPill,
}

/// Request payload for explicit preview fetches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPreviewRequest {
    pub asset_id: String,
    pub tier: PreviewTier,
    pub frame_epoch: u64,
}

/// Wire format requested from `/api/media/{thumb,preview,full}/:id?format=...`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewOutputFormat {
    Jpeg,
    Webp,
    Png,
}

impl PreviewOutputFormat {
    pub fn from_query_param(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "jpeg" | "jpg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            "png" => Some(Self::Png),
            _ => None,
        }
    }

    pub const fn query_param(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
            Self::Png => "png",
        }
    }

    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Png => "image/png",
        }
    }
}

/// Cached encoded preview entry stored inside [`MediaPreviewCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPreviewEntry {
    pub encoded_bytes: Vec<u8>,
    pub content_type: &'static str,
    pub etag: String,
    pub width: u32,
    pub height: u32,
    pub from_surrogate: bool,
    pub source_label: Option<String>,
    pub color_space: String,
    pub icc_profile: Option<Vec<u8>>,
}

/// Encodes raw bytes as standard Base64.
pub fn encode_base64(input: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(input)
}

/// Decodes standard Base64 into raw bytes.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let trimmed = input.trim();
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|e| format!("invalid base64: {e}"))
}

/// Returns `true` when raw ICC profile bytes carry a Display-P3 descriptor signature (ASCII or UTF-16BE).
pub fn icc_looks_like_display_p3(icc: &[u8]) -> bool {
    const UTF16_DISPLAY_P3: &[u8] = &[
        0, b'D', 0, b'i', 0, b's', 0, b'p', 0, b'l', 0, b'a', 0, b'y', 0, b' ', 0, b'P', 0, b'3',
    ];
    const UTF16_DISPLAYP3: &[u8] = &[
        0, b'D', 0, b'i', 0, b's', 0, b'p', 0, b'l', 0, b'a', 0, b'y', 0, b'P', 0, b'3',
    ];
    const UTF16_DCI_P3: &[u8] = &[0, b'D', 0, b'C', 0, b'I', 0, b'-', 0, b'P', 0, b'3'];
    icc.windows(b"Display P3".len()).any(|w| w == b"Display P3")
        || icc.windows(b"DisplayP3".len()).any(|w| w == b"DisplayP3")
        || icc.windows(b"DCI-P3".len()).any(|w| w == b"DCI-P3")
        || icc
            .windows(UTF16_DISPLAY_P3.len())
            .any(|w| w == UTF16_DISPLAY_P3)
        || icc
            .windows(UTF16_DISPLAYP3.len())
            .any(|w| w == UTF16_DISPLAYP3)
        || icc.windows(UTF16_DCI_P3.len()).any(|w| w == UTF16_DCI_P3)
}

/// Human-readable color space label derived from decoded `libimg` colorimetry / ICC profile.
pub fn color_space_label(color: &ColorInfo) -> String {
    if color.primaries == Primaries::DisplayP3
        || color.cicp.is_some_and(|c| c.color_primaries == 12)
        || color
            .icc_profile
            .as_deref()
            .is_some_and(icc_looks_like_display_p3)
    {
        "Display P3".to_owned()
    } else if color.primaries == Primaries::Rec2020
        || color.cicp.is_some_and(|c| c.color_primaries == 9)
    {
        "Rec. 2020".to_owned()
    } else if color.icc_profile.is_some() {
        "ICC".to_owned()
    } else {
        "sRGB".to_owned()
    }
}

/// Encodes an RGBA8 pixel buffer as PNG, optionally embedding `icc_profile` and Display-P3 primaries/CICP.
pub fn encode_rgba8_to_png_with_icc(
    width: u32,
    height: u32,
    rgba: &[u8],
    display_p3: bool,
    icc_profile: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false)
        .map_err(|e| e.to_string())?;
    let mut spec = ImageSpec::new(width, height, fmt).map_err(|e| e.to_string())?;
    if display_p3 || icc_profile.is_some() {
        spec.color = ColorInfo::srgb();
        if display_p3 {
            spec.color.primaries = Primaries::DisplayP3;
            spec.color.cicp = Some(Cicp::DISPLAY_P3);
        }
        if let Some(icc) = icc_profile {
            spec.color.icc_profile = Some(Arc::from(icc));
        }
    }
    encode_png(&spec, rgba).map_err(|e| e.to_string())
}

fn decode_oriented_preview_bytes(
    bytes: &[u8],
    budget: &ResourceBudget,
) -> Result<DecodedImage, String> {
    #[cfg(not(target_arch = "wasm32"))]
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return decode_jpeg_scaled(
            bytes,
            JpegScaledDecodeOptions {
                scale: JpegScale::Full,
                apply_orientation: true,
            },
            budget,
        )
        .map_err(|e| e.to_string());
    }
    decode_auto(bytes, budget)
        .map(|(_, img)| img)
        .map_err(|e| e.to_string())
}

/// Transcodes a [`CachedPreviewEntry`] to `target_fmt` (`jpeg`, `webp`, `png`), preserving EXIF
/// orientation and any Display-P3 / embedded ICC profile on the wire.
pub fn encode_preview_entry_as(
    entry: &CachedPreviewEntry,
    target_fmt: PreviewOutputFormat,
) -> Result<(Vec<u8>, &'static str), String> {
    if entry.content_type == target_fmt.content_type() {
        return Ok((entry.encoded_bytes.clone(), entry.content_type));
    }
    let budget = ResourceBudget {
        max_live_bytes: 128 * 1024 * 1024,
        max_total_bytes: 256 * 1024 * 1024,
        max_pixels: 100_000_000,
        ..ResourceBudget::default()
    };
    let decoded = decode_oriented_preview_bytes(&entry.encoded_bytes, &budget)?;
    let (w, h, rgba) = decoded_image_to_rgba8(&decoded)?;
    let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false)
        .map_err(|e| e.to_string())?;
    let mut spec = ImageSpec::new(w, h, fmt).map_err(|e| e.to_string())?;
    spec.color = decoded.spec.color.clone();
    if spec.color.icc_profile.is_none()
        && let Some(icc) = &entry.icc_profile
    {
        spec.color.icc_profile = Some(Arc::from(icc.as_slice()));
    }
    if entry.color_space == "Display P3" {
        spec.color.primaries = Primaries::DisplayP3;
        if spec.color.cicp.is_none() {
            spec.color.cicp = Some(Cicp::DISPLAY_P3);
        }
    }

    match target_fmt {
        PreviewOutputFormat::Png => {
            let bytes = encode_png(&spec, &rgba).map_err(|e| e.to_string())?;
            Ok((bytes, "image/png"))
        }
        PreviewOutputFormat::Webp => {
            let bytes = encode_webp(&spec, &rgba).map_err(|e| e.to_string())?;
            Ok((bytes, "image/webp"))
        }
        PreviewOutputFormat::Jpeg => {
            let opts = JpegEncodeOptions {
                quality: 90,
                ..JpegEncodeOptions::default()
            };
            let mut jpg =
                encode_jpeg_with_options(&spec, &rgba, opts).map_err(|e| e.to_string())?;
            if let Some(icc) = spec.color.icc_profile.as_deref() {
                jpg = embed_jpeg_icc(&jpg, icc, &budget).map_err(|e| e.to_string())?;
            }
            Ok((jpg, "image/jpeg"))
        }
    }
}

/// Bounded in-memory LRU cache keyed by `(asset_id, PreviewTier)`.
#[derive(Debug)]
pub struct MediaPreviewCache {
    max_entries: usize,
    max_bytes: usize,
    current_bytes: usize,
    entries: HashMap<(String, PreviewTier), CachedPreviewEntry>,
    order: VecDeque<(String, PreviewTier)>,
}

impl Default for MediaPreviewCache {
    fn default() -> Self {
        Self::new(
            DEFAULT_PREVIEW_CACHE_MAX_ENTRIES,
            DEFAULT_PREVIEW_CACHE_MAX_BYTES,
        )
    }
}

impl MediaPreviewCache {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            current_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.current_bytes = 0;
    }

    fn touch_key(&mut self, key: &(String, PreviewTier)) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    pub fn get(&mut self, asset_id: &str, tier: PreviewTier) -> Option<CachedPreviewEntry> {
        let key = (asset_id.to_owned(), tier);
        let cloned = self.entries.get(&key).cloned();
        if cloned.is_some() {
            self.touch_key(&key);
        }
        cloned
    }

    pub fn insert(&mut self, asset_id: String, tier: PreviewTier, entry: CachedPreviewEntry) {
        let key = (asset_id, tier);
        if let Some(prev) = self.entries.remove(&key) {
            let prev_bytes = prev
                .encoded_bytes
                .len()
                .saturating_add(prev.icc_profile.as_ref().map_or(0, Vec::len));
            self.current_bytes = self.current_bytes.saturating_sub(prev_bytes);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        let entry_bytes = entry
            .encoded_bytes
            .len()
            .saturating_add(entry.icc_profile.as_ref().map_or(0, Vec::len));
        if entry_bytes > self.max_bytes {
            return;
        }
        while (self.entries.len() >= self.max_entries
            || self.current_bytes.saturating_add(entry_bytes) > self.max_bytes)
            && let Some(oldest) = self.order.pop_front()
        {
            if let Some(evicted) = self.entries.remove(&oldest) {
                let ev_bytes = evicted
                    .encoded_bytes
                    .len()
                    .saturating_add(evicted.icc_profile.as_ref().map_or(0, Vec::len));
                self.current_bytes = self.current_bytes.saturating_sub(ev_bytes);
            }
        }
        self.current_bytes = self.current_bytes.saturating_add(entry_bytes);
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
    }
}

/// Converts any `libimg-codec` [`DecodedImage`] to tight RGBA8 bytes `(width, height, rgba)`.
pub fn decoded_image_to_rgba8(img: &DecodedImage) -> Result<(u32, u32, Vec<u8>), String> {
    let w = img.spec.width;
    let h = img.spec.height;
    let px = (w as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| "image dimensions overflow".to_owned())?;
    let rgba_bytes = px
        .checked_mul(4)
        .ok_or_else(|| "RGBA buffer dimensions overflow".to_owned())?;
    let rgb_bytes = px
        .checked_mul(3)
        .ok_or_else(|| "RGB buffer dimensions overflow".to_owned())?;
    if img.spec.format.layout == ChannelLayout::Rgba
        && img.spec.format.sample_type == SampleType::U8
        && !img.spec.format.is_planar
        && img.data.len() >= rgba_bytes
    {
        return Ok((w, h, img.data[..rgba_bytes].to_vec()));
    }
    if img.spec.format.layout == ChannelLayout::Rgb
        && img.spec.format.sample_type == SampleType::U8
        && !img.spec.format.is_planar
        && img.data.len() >= rgb_bytes
    {
        let mut rgba = Vec::with_capacity(rgba_bytes);
        let (rgb_chunks, _) = img.data[..rgb_bytes].as_chunks::<3>();
        for chunk in rgb_chunks {
            rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
        }
        return Ok((w, h, rgba));
    }
    if img.spec.format.layout == ChannelLayout::Gray
        && img.spec.format.sample_type == SampleType::U8
        && !img.spec.format.is_planar
        && img.data.len() >= px
    {
        let mut rgba = Vec::with_capacity(rgba_bytes);
        for &v in &img.data[..px] {
            rgba.extend_from_slice(&[v, v, v, 255]);
        }
        return Ok((w, h, rgba));
    }
    let floats = img.to_rgba_f32().map_err(|e| e.to_string())?;
    let mut rgba = Vec::with_capacity(floats.len().saturating_mul(4));
    for [r, g, b, a] in floats {
        rgba.push((r.clamp(0.0, 1.0) * 255.0).round() as u8);
        rgba.push((g.clamp(0.0, 1.0) * 255.0).round() as u8);
        rgba.push((b.clamp(0.0, 1.0) * 255.0).round() as u8);
        rgba.push((a.clamp(0.0, 1.0) * 255.0).round() as u8);
    }
    Ok((w, h, rgba))
}

/// Fast nearest-neighbor downscale for RGBA8 preview buffers so oversized images fit `max_edge`.
pub fn downscale_rgba8(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    max_edge: u32,
) -> (u32, u32, Vec<u8>) {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if max_edge == 0
        || (width <= max_edge && height <= max_edge)
        || width == 0
        || height == 0
        || rgba.len() < expected
    {
        return (width, height, rgba);
    }
    let (new_w, new_h) = if width >= height {
        let nw = max_edge;
        let nh = (((height as u64) * (max_edge as u64) + (width as u64 / 2)) / (width as u64))
            .max(1) as u32;
        (nw, nh)
    } else {
        let nh = max_edge;
        let nw = (((width as u64) * (max_edge as u64) + (height as u64 / 2)) / (height as u64))
            .max(1) as u32;
        (nw, nh)
    };
    let mut out = vec![0u8; (new_w as usize) * (new_h as usize) * 4];
    for dy in 0..new_h {
        let sy = ((dy as u64 * height as u64) / new_h as u64).min((height - 1) as u64) as usize;
        for dx in 0..new_w {
            let sx = ((dx as u64 * width as u64) / new_w as u64).min((width - 1) as u64) as usize;
            let src_idx = (sy * width as usize + sx) * 4;
            let dst_idx = (dy as usize * new_w as usize + dx as usize) * 4;
            out[dst_idx..dst_idx + 4].copy_from_slice(&rgba[src_idx..src_idx + 4]);
        }
    }
    (new_w, new_h, out)
}

/// Decodes encoded preview bytes (JPEG/PNG/TIFF/WebP) via `libimg-codec` into [`MediaPreviewImage`].
pub fn decode_preview_bytes_with_libimg(
    asset_id: &str,
    tier: PreviewTier,
    frame_epoch: u64,
    bytes: &[u8],
    from_surrogate: bool,
    source_label: Option<String>,
    etag: Option<String>,
) -> Result<MediaPreviewImage, String> {
    let budget = ResourceBudget {
        max_live_bytes: 128 * 1024 * 1024,
        max_total_bytes: 256 * 1024 * 1024,
        max_pixels: 100_000_000,
        ..ResourceBudget::default()
    };
    let decoded = decode_oriented_preview_bytes(bytes, &budget)?;
    let color_space = color_space_label(&decoded.spec.color);
    let icc_profile = decoded
        .spec
        .color
        .icc_profile
        .as_deref()
        .map(|b| b.to_vec());
    let (w, h, rgba) = decoded_image_to_rgba8(&decoded)?;
    let histogram = RgbHistogram::from_rgba8(&rgba);
    Ok(MediaPreviewImage {
        asset_id: asset_id.to_owned(),
        tier,
        frame_epoch,
        width: w,
        height: h,
        rgba,
        from_surrogate,
        source_label,
        etag,
        color_space: Some(color_space),
        icc_profile,
        histogram,
    })
}

/// Extracts an embedded JPEG preview slice from JPEG (EXIF IFD1), TIFF/DNG/RAW IFDs,
/// or ISOBMFF/CR3 preview boxes in `< 1 ms` without decoding RAW mosaic pixels.
pub fn extract_embedded_jpeg_from_bytes(src: &[u8], prefer_largest: bool) -> Option<&[u8]> {
    if src.len() < 12 {
        return None;
    }
    // 1. JPEG container: check APP1 Exif IFD1 embedded thumbnail if present.
    if src.starts_with(&[0xFF, 0xD8, 0xFF])
        && let Some(exif_thumb) = extract_jpeg_app1_ifd1_thumb(src)
    {
        return Some(exif_thumb);
    }

    // 2. TIFF / DNG / CR2 / NEF / ARW / ORF / PEF / RW2 container.
    if let Some(tiff_thumb) = extract_tiff_embedded_jpeg(src, prefer_largest) {
        return Some(tiff_thumb);
    }

    // 3. ISOBMFF / CR3 / HEIF preview boxes (`uuid` / `prvw` / `thmb`).
    if src.len() >= 12 && &src[4..8] == b"ftyp" {
        return scan_bounded_jpeg_soi_eoi(src, prefer_largest);
    }

    // 4. Fuji RAF header: read exact BE JPEG offset/len at 84..92 first, then bounded scan.
    if src.starts_with(b"FUJIFILMCCD-RAW ") {
        if src.len() >= 92 {
            let off = u32::from_be_bytes([src[84], src[85], src[86], src[87]]) as usize;
            let len = u32::from_be_bytes([src[88], src[89], src[90], src[91]]) as usize;
            if len >= 128
                && off.saturating_add(len) <= src.len()
                && src[off..off + len].starts_with(&[0xFF, 0xD8, 0xFF])
                && !looks_like_lossless_sof3(&src[off..off + len])
            {
                return Some(&src[off..off + len]);
            }
        }
        return scan_bounded_jpeg_soi_eoi(src, prefer_largest);
    }

    // 5. Lightroom Classic `.lrprev` pyramid envelope (`AgHg` header + embedded JPEG levels).
    if src.starts_with(b"AgHg") {
        return scan_bounded_jpeg_soi_eoi(src, prefer_largest);
    }

    None
}

/// Extracts an EXIF APP1 IFD1 thumbnail from a JPEG byte slice if present.
pub fn extract_jpeg_app1_ifd1_thumb(src: &[u8]) -> Option<&[u8]> {
    let mut pos = 2usize;
    let mut segments = 0u32;
    while pos + 4 <= src.len() && segments < 64 {
        if src[pos] != 0xFF {
            break;
        }
        while pos < src.len() && src[pos] == 0xFF {
            pos += 1;
        }
        if pos >= src.len() {
            break;
        }
        let marker = src[pos];
        pos += 1;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > src.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([src[pos], src[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > src.len() {
            break;
        }
        let payload = &src[pos + 2..pos + seg_len];
        if marker == 0xE1 && payload.starts_with(b"Exif\0\0") {
            let tiff = &payload[6..];
            if let Some(thumb) = extract_tiff_embedded_jpeg(tiff, false) {
                return Some(thumb);
            }
        }
        pos += seg_len;
        segments += 1;
    }
    None
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, b: &[u8]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes([b[0], b[1]]),
            Self::Big => u16::from_be_bytes([b[0], b[1]]),
        }
    }

    fn u32(self, b: &[u8]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Self::Big => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        }
    }
}

fn parse_tiff_endian(src: &[u8]) -> Option<(Endian, u32)> {
    if src.len() < 8 {
        return None;
    }
    let endian = match &src[0..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => return None,
    };
    let magic = endian.u16(&src[2..4]);
    if !matches!(magic, 42 | 0x4F52 | 0x0055) {
        return None;
    }
    let ifd0 = endian.u32(&src[4..8]);
    Some((endian, ifd0))
}

fn read_ifd_scalar_u32(src: &[u8], endian: Endian, entry: &[u8]) -> Option<u32> {
    let ty = endian.u16(&entry[2..4]);
    let count = endian.u32(&entry[4..8]);
    if count != 1 {
        return None;
    }
    match ty {
        3 => Some(endian.u16(&entry[8..10]) as u32),
        4 | 13 => Some(endian.u32(&entry[8..12])),
        _ => {
            let _ = src;
            None
        }
    }
}

fn read_ifd_u32_array(src: &[u8], endian: Endian, entry: &[u8], max_items: usize) -> Vec<u32> {
    let ty = endian.u16(&entry[2..4]);
    let count = endian.u32(&entry[4..8]) as usize;
    if count == 0 || count > max_items {
        return Vec::new();
    }
    if count == 1 {
        return read_ifd_scalar_u32(src, endian, entry)
            .into_iter()
            .collect();
    }
    if ty == 3 && count == 2 {
        return vec![
            endian.u16(&entry[8..10]) as u32,
            endian.u16(&entry[10..12]) as u32,
        ];
    }
    let elem_size = match ty {
        3 => 2usize,
        4 | 13 => 4usize,
        _ => return Vec::new(),
    };
    let offset = endian.u32(&entry[8..12]) as usize;
    let total = count.saturating_mul(elem_size);
    if offset.saturating_add(total) > src.len() {
        return Vec::new();
    }
    let data = &src[offset..offset + total];
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * elem_size;
        let val = if elem_size == 2 {
            endian.u16(&data[base..base + 2]) as u32
        } else {
            endian.u32(&data[base..base + 4])
        };
        out.push(val);
    }
    out
}

fn extract_tiff_embedded_jpeg(src: &[u8], prefer_largest: bool) -> Option<&[u8]> {
    let (endian, ifd0) = parse_tiff_endian(src)?;
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut candidates: Vec<&[u8]> = Vec::new();
    queue.push_back(ifd0 as usize);

    let mut visited_ifds = 0usize;
    while let Some(ifd_off) = queue.pop_front() {
        if visited_ifds >= 32 || !visited.insert(ifd_off) {
            continue;
        }
        if ifd_off.saturating_add(2) > src.len() {
            continue;
        }
        visited_ifds += 1;
        let n_entries = endian.u16(&src[ifd_off..ifd_off + 2]) as usize;
        if n_entries == 0 || n_entries > 256 {
            continue;
        }
        let table_start = ifd_off + 2;
        let table_end = table_start.saturating_add(n_entries * 12);
        if table_end.saturating_add(4) > src.len() {
            continue;
        }

        let mut jpg_off: Option<usize> = None;
        let mut jpg_len: Option<usize> = None;
        let mut strip_off: Option<usize> = None;
        let mut strip_len: Option<usize> = None;
        let mut compression: Option<u32> = None;

        for i in 0..n_entries {
            let entry = &src[table_start + i * 12..table_start + (i + 1) * 12];
            let tag = endian.u16(&entry[0..2]);
            match tag {
                0x0103 => compression = read_ifd_scalar_u32(src, endian, entry),
                0x0111 => strip_off = read_ifd_scalar_u32(src, endian, entry).map(|v| v as usize),
                0x0117 => strip_len = read_ifd_scalar_u32(src, endian, entry).map(|v| v as usize),
                0x0201 => jpg_off = read_ifd_scalar_u32(src, endian, entry).map(|v| v as usize),
                0x0202 => jpg_len = read_ifd_scalar_u32(src, endian, entry).map(|v| v as usize),
                0x014A | 0x8769 => {
                    for sub in read_ifd_u32_array(src, endian, entry, 16) {
                        queue.push_back(sub as usize);
                    }
                }
                _ => {}
            }
        }

        let next_ifd = endian.u32(&src[table_end..table_end + 4]) as usize;
        if next_ifd > 0 {
            queue.push_back(next_ifd);
        }

        if let (Some(off), Some(len)) = (jpg_off, jpg_len)
            && len >= 64
            && off.saturating_add(len) <= src.len()
        {
            let slice = &src[off..off + len];
            if slice.starts_with(&[0xFF, 0xD8, 0xFF]) && !looks_like_lossless_sof3(slice) {
                candidates.push(slice);
            }
        }
        if matches!(compression, None | Some(6 | 7))
            && let (Some(off), Some(len)) = (strip_off, strip_len)
            && len >= 64
            && off.saturating_add(len) <= src.len()
        {
            let slice = &src[off..off + len];
            if slice.starts_with(&[0xFF, 0xD8, 0xFF]) && !looks_like_lossless_sof3(slice) {
                candidates.push(slice);
            }
        }
    }

    if prefer_largest {
        candidates.into_iter().max_by_key(|s| s.len())
    } else {
        candidates.into_iter().min_by_key(|s| s.len())
    }
}

enum JpegEoiScan {
    Found(usize),
    NoEoiInTail,
    InvalidMarker,
}

/// Walks JPEG marker segments through SOS (`0xDA`) before locating the outer `0xFF 0xD9` EOI,
/// preventing nested APP1 EXIF IFD1 thumbnails from prematurely truncating the JPEG stream.
fn find_jpeg_eoi_after_markers(buf: &[u8], start: usize) -> JpegEoiScan {
    let Some(mut pos) = start.checked_add(2) else {
        return JpegEoiScan::InvalidMarker;
    };
    let mut segs = 0u32;
    while pos + 4 <= buf.len() && segs < 256 {
        if buf[pos] != 0xFF {
            return JpegEoiScan::InvalidMarker;
        }
        while pos < buf.len() && buf[pos] == 0xFF {
            pos += 1;
        }
        if pos >= buf.len() {
            return JpegEoiScan::InvalidMarker;
        }
        let marker = buf[pos];
        pos += 1;
        if marker == 0xD9 {
            return JpegEoiScan::Found(pos);
        }
        if marker == 0xDA {
            // Reached SOS entropy-coded scan; find trailing EOI (skipping stuffed 0xFF 0x00 and RSTn).
            while pos + 1 < buf.len() {
                if buf[pos] == 0xFF {
                    let next = buf[pos + 1];
                    if next == 0xD9 {
                        return JpegEoiScan::Found(pos + 2);
                    }
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) || next == 0xFF {
                        pos += if next == 0xFF { 1 } else { 2 };
                        continue;
                    }
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            return JpegEoiScan::NoEoiInTail;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > buf.len() {
            return JpegEoiScan::InvalidMarker;
        }
        let seg_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > buf.len() {
            return JpegEoiScan::InvalidMarker;
        }
        pos += seg_len;
        segs += 1;
    }
    JpegEoiScan::InvalidMarker
}

fn scan_bounded_jpeg_soi_eoi(src: &[u8], prefer_largest: bool) -> Option<&[u8]> {
    let scan_len = src.len().min(8 * 1024 * 1024);
    let buf = &src[..scan_len];
    let mut candidates = Vec::new();
    let mut i = 0usize;
    let mut attempts = 0usize;
    while i + 4 < buf.len() && attempts < 32 {
        if buf[i] == 0xFF && buf[i + 1] == 0xD8 && buf[i + 2] == 0xFF {
            attempts += 1;
            match find_jpeg_eoi_after_markers(buf, i) {
                JpegEoiScan::Found(end) => {
                    let slice = &buf[i..end];
                    if slice.len() >= 128 && !looks_like_lossless_sof3(slice) {
                        candidates.push(slice);
                    }
                    i = end;
                }
                JpegEoiScan::NoEoiInTail => break,
                JpegEoiScan::InvalidMarker => i += 2,
            }
        } else {
            i += 1;
        }
    }
    if prefer_largest {
        candidates.into_iter().max_by_key(|s| s.len())
    } else {
        candidates.into_iter().min_by_key(|s| s.len())
    }
}

/// Returns `true` when `jpeg` contains a lossless SOF3/SOF7/SOF11/SOF15 frame header.
pub fn looks_like_lossless_sof3(jpeg: &[u8]) -> bool {
    let mut pos = 2usize;
    let mut segs = 0u32;
    while pos + 4 <= jpeg.len() && segs < 128 {
        if jpeg[pos] != 0xFF {
            break;
        }
        while pos < jpeg.len() && jpeg[pos] == 0xFF {
            pos += 1;
        }
        if pos >= jpeg.len() {
            break;
        }
        let m = jpeg[pos];
        pos += 1;
        if m == 0xC3 || m == 0xC7 || m == 0xCB || m == 0xCF {
            return true;
        }
        if matches!(m, 0xC0 | 0xC1 | 0xC2 | 0xDA | 0xD9) {
            return false;
        }
        if (0xD0..=0xD7).contains(&m) || m == 0x01 {
            continue;
        }
        if pos + 2 > jpeg.len() {
            break;
        }
        let len = u16::from_be_bytes([jpeg[pos], jpeg[pos + 1]]) as usize;
        if len < 2 || pos + len > jpeg.len() {
            break;
        }
        pos += len;
        segs += 1;
    }
    false
}
