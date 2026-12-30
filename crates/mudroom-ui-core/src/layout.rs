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
