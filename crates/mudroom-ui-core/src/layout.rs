use serde::{Deserialize, Serialize};

/// Viewport width threshold (in logical pixels) below which Mudroom UI switches
/// to [`LayoutMode::CompactMobile`].
pub const MOBILE_BREAKPOINT_PX: f32 = 720.0;

/// Minimum touch target height (in logical pixels) for mobile/PWA controls.
pub const TOUCH_TARGET_MIN_PX: f32 = 44.0;

/// Responsive layout mode derived from current viewport width.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    Desktop,
    CompactMobile,
}

impl LayoutMode {
    /// Selects [`LayoutMode::CompactMobile`] when `width_px < 720.0`, and
    /// [`LayoutMode::Desktop`] otherwise (including non-finite fallback).
    pub fn from_viewport_width(width_px: f32) -> Self {
        if width_px.is_finite() && width_px < MOBILE_BREAKPOINT_PX {
            Self::CompactMobile
        } else {
            Self::Desktop
        }
    }

    pub const fn is_compact(self) -> bool {
        matches!(self, Self::CompactMobile)
    }

    /// Number of route/telemetry columns recommended for this layout mode.
    pub const fn grid_columns(self) -> usize {
        match self {
            Self::Desktop => 2,
            Self::CompactMobile => 1,
        }
    }

    /// Minimum interactive button height in logical pixels.
    pub const fn button_min_height(self) -> f32 {
        match self {
            Self::Desktop => 28.0,
            Self::CompactMobile => TOUCH_TARGET_MIN_PX,
        }
    }
}

/// Top-level workspace mode in Mudroom UI (`I/O` vs `Catalog`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiMode {
    #[default]
    #[serde(alias = "transport")]
    Io,
    Catalog,
}

impl UiMode {
    pub const ALL: [Self; 2] = [Self::Io, Self::Catalog];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Io => "I/O",
            Self::Catalog => "Catalog",
        }
    }
}

/// Active primary tab when rendering in [`LayoutMode::CompactMobile`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileTab {
    #[default]
    Route,
    Plan,
    Telemetry,
    Doctor,
}

impl MobileTab {
    pub const ALL: [Self; 4] = [Self::Route, Self::Plan, Self::Telemetry, Self::Doctor];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Route => "Route",
            Self::Plan => "Plan",
            Self::Telemetry => "Telemetry",
            Self::Doctor => "Doctor",
        }
    }
}

/// Active sub-tab when rendering [`UiMode::Catalog`] in [`LayoutMode::CompactMobile`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogMobileTab {
    #[default]
    Browse,
    Facets,
    Inspect,
    Convert,
}

impl CatalogMobileTab {
    pub const ALL: [Self; 4] = [Self::Browse, Self::Facets, Self::Inspect, Self::Convert];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Browse => "Browse",
            Self::Facets => "Facets",
            Self::Inspect => "Inspect",
            Self::Convert => "Convert",
        }
    }
}

/// 4-tier responsive layout classification derived from `safe_rect` dimensions (`specs/ui-platforms.md` §2.3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutClass {
    CompactMobile,
    CompactLandscape,
    Tablet,
    #[default]
    Desktop,
}

impl LayoutClass {
    pub fn from_safe_viewport(safe_width_pt: f32, safe_height_pt: f32) -> Self {
        if !safe_width_pt.is_finite() || !safe_height_pt.is_finite() {
            return Self::Desktop;
        }
        if safe_width_pt < MOBILE_BREAKPOINT_PX {
            Self::CompactMobile
        } else if safe_height_pt < 520.0 {
            Self::CompactLandscape
        } else if safe_width_pt < 960.0 {
            Self::Tablet
        } else {
            Self::Desktop
        }
    }

    pub const fn is_touch_first(self) -> bool {
        matches!(self, Self::CompactMobile | Self::CompactLandscape)
    }

    pub const fn button_min_height(self, coarse_pointer: bool) -> f32 {
        if self.is_touch_first() || coarse_pointer {
            TOUCH_TARGET_MIN_PX
        } else {
            28.0
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SafeAreaInsets {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyboardInset {
    pub visible: bool,
    pub height_pt: f32,
}

impl SafeAreaInsets {
    pub fn effective_bottom(self, keyboard: KeyboardInset) -> f32 {
        let kb = if keyboard.visible && keyboard.height_pt.is_finite() {
            keyboard.height_pt.max(0.0)
        } else {
            0.0
        };
        let base = if self.bottom.is_finite() {
            self.bottom.max(0.0)
        } else {
            0.0
        };
        base.max(kb)
    }
}

pub fn is_short_height(safe_height_pt: f32, keyboard: KeyboardInset) -> bool {
    (safe_height_pt.is_finite() && safe_height_pt < 520.0) || keyboard.visible
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    pub touch_only: bool,
    pub coarse_pointer: bool,
    pub has_directory_picker: bool,
    pub has_share_sheet: bool,
    pub has_local_backend: bool,
    pub supports_hdr_edr: bool,
}

/// Top-level route across the unified 6-view Web/Tauri UI (`web/`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebView {
    Onboarding,
    #[default]
    Io,
    Catalog,
    Edit,
    People,
    Settings,
}

impl WebView {
    pub const ALL: [Self; 6] = [
        Self::Onboarding,
        Self::Io,
        Self::Catalog,
        Self::Edit,
        Self::People,
        Self::Settings,
    ];

    pub const fn route(self) -> &'static str {
        match self {
            Self::Onboarding => "/onboarding",
            Self::Io => "/io",
            Self::Catalog => "/catalog",
            Self::Edit => "/edit",
            Self::People => "/people",
            Self::Settings => "/settings",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Onboarding => "Library",
            Self::Io => "I/O",
            Self::Catalog => "Catalog",
            Self::Edit => "Edit",
            Self::People => "People",
            Self::Settings => "Settings",
        }
    }
}

/// Mutually exclusive per-region lifecycle state (`specs/ui-platforms.md` §2.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RegionState {
    ColdLoading,
    Empty {
        filtered: bool,
    },
    Populated {
        total: usize,
        loaded: usize,
    },
    Error {
        message: String,
        retryable: bool,
        has_cached: bool,
    },
    OfflineStale {
        pending_ops: usize,
        as_of_label: String,
    },
    PendingOptimistic {
        op_id: u64,
        resolving: bool,
    },
    ConflictReview {
        pending_conflicts: usize,
    },
    QueuedSync {
        pending_ops: usize,
    },
}
