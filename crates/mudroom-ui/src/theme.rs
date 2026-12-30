use egui::{Color32, CornerRadius, Margin, Stroke, Style, Visuals};
use mudroom_ui_core::{
    CatalogCheckoutMode, CatalogFidelityTier, EndpointHealthStatus, LaneStatus, PlanRowAction,
    TransferRunState,
};

/// Semantic color palette adapted for high-contrast darkroom (default) and daylight modes.
#[derive(Debug, Clone, Copy)]
pub struct MudroomPalette {
    pub bg: Color32,
    pub surface: Color32,
    pub soft: Color32,
    pub border: Color32,
    /// High-contrast border (>= 3.0:1 WCAG 1.4.11) for interactive controls.
    pub border_strong: Color32,
    pub fg: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub err: Color32,
}

impl MudroomPalette {
    pub const fn dark() -> Self {
        Self {
            bg: Color32::from_rgb(13, 17, 23),
            surface: Color32::from_rgb(22, 27, 34),
            soft: Color32::from_rgb(28, 33, 41),
            border: Color32::from_rgb(48, 54, 61),
            border_strong: Color32::from_rgb(120, 128, 138),
            fg: Color32::from_rgb(230, 237, 243),
            muted: Color32::from_rgb(139, 148, 158),
            accent: Color32::from_rgb(88, 166, 255),
            ok: Color32::from_rgb(63, 185, 80),
            warn: Color32::from_rgb(210, 153, 34),
            err: Color32::from_rgb(248, 81, 73),
        }
    }

    pub const fn light() -> Self {
        Self {
            bg: Color32::from_rgb(246, 248, 250),
            surface: Color32::from_rgb(255, 255, 255),
            soft: Color32::from_rgb(240, 243, 246),
            border: Color32::from_rgb(208, 215, 222),
            border_strong: Color32::from_rgb(110, 119, 129),
            fg: Color32::from_rgb(31, 35, 40),
            muted: Color32::from_rgb(99, 108, 118),
            accent: Color32::from_rgb(9, 105, 218),
            ok: Color32::from_rgb(26, 127, 55),
            warn: Color32::from_rgb(154, 103, 0),
            err: Color32::from_rgb(207, 34, 46),
        }
    }

    pub const fn for_mode(dark_mode: bool) -> Self {
        if dark_mode {
            Self::dark()
        } else {
            Self::light()
        }
    }

    pub const fn run_state_color(self, state: TransferRunState) -> Color32 {
        match state {
            TransferRunState::Idle => self.muted,
            TransferRunState::Planning | TransferRunState::Running => self.accent,
            TransferRunState::Cancelling => self.warn,
            TransferRunState::Completed => self.ok,
            TransferRunState::Cancelled => self.warn,
            TransferRunState::Failed => self.err,
        }
    }

    pub const fn lane_status_color(self, status: LaneStatus) -> Color32 {
        match status {
            LaneStatus::Pending => self.muted,
            LaneStatus::Active => self.accent,
            LaneStatus::Done => self.ok,
            LaneStatus::PartialError => self.err,
            LaneStatus::Cancelled => self.warn,
        }
    }

    pub const fn health_color(self, status: EndpointHealthStatus) -> Color32 {
        match status {
            EndpointHealthStatus::Ready => self.ok,
            EndpointHealthStatus::Warning => self.warn,
            EndpointHealthStatus::MissingEnv | EndpointHealthStatus::InvalidUri => self.err,
        }
    }

    pub const fn plan_action_color(self, action: PlanRowAction) -> Color32 {
        match action {
            PlanRowAction::Transfer => self.ok,
            PlanRowAction::IgnoredByGlob => self.warn,
            PlanRowAction::AlreadyCompleted => self.muted,
        }
    }

    pub const fn fidelity_color(self, tier: CatalogFidelityTier) -> Color32 {
        match tier {
            CatalogFidelityTier::Lossless => self.ok,
            CatalogFidelityTier::Approximate => self.warn,
            CatalogFidelityTier::Passthrough => self.accent,
        }
    }

    pub const fn checkout_mode_color(self, mode: CatalogCheckoutMode, pending: usize) -> Color32 {
        match mode {
            CatalogCheckoutMode::Online if pending == 0 => self.ok,
            CatalogCheckoutMode::Online | CatalogCheckoutMode::Offline => self.warn,
        }
    }

    pub fn color_label_swatch(self, label: &str) -> Color32 {
        match label.trim().to_ascii_lowercase().as_str() {
            "red" => Color32::from_rgb(235, 87, 87),
            "orange" => Color32::from_rgb(242, 153, 74),
            "yellow" => Color32::from_rgb(242, 201, 76),
            "green" => Color32::from_rgb(39, 174, 96),
            "blue" => Color32::from_rgb(47, 128, 237),
            "pink" => Color32::from_rgb(235, 108, 178),
            "purple" | "magenta" => Color32::from_rgb(155, 81, 224),
            _ => self.muted,
        }
    }
}

/// Returns the PWA `<meta id="theme-color-meta">` hex background matching `MudroomPalette`.
pub const fn theme_color_hex(dark_mode: bool) -> &'static str {
    if dark_mode { "#0d1117" } else { "#f6f8fa" }
}

/// Synchronizes `<meta id="theme-color-meta">` and root background on wasm32 PWA builds.
pub fn sync_pwa_theme_color(dark_mode: bool) {
    #[cfg(target_arch = "wasm32")]
    {
        let hex = theme_color_hex(dark_mode);
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            if let Some(meta) = doc.get_element_by_id("theme-color-meta") {
                let _ = meta.set_attribute("content", hex);
            }
            if let Some(root) = doc.document_element() {
                let _ = root.set_attribute("style", &format!("background: {hex};"));
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = dark_mode;
}

pub fn apply_theme(ctx: &egui::Context, dark_mode: bool) {
    sync_pwa_theme_color(dark_mode);
    let pal = MudroomPalette::for_mode(dark_mode);
    let mut visuals = if dark_mode {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.panel_fill = pal.bg;
    visuals.window_fill = pal.surface;
    visuals.extreme_bg_color = pal.soft;
    visuals.faint_bg_color = pal.soft;
    visuals.widgets.noninteractive.bg_fill = pal.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, pal.fg);
    visuals.widgets.inactive.bg_fill = pal.soft;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, pal.border_strong);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, pal.accent);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, pal.accent);
    visuals.selection.bg_fill = pal.accent.linear_multiply(0.25);
    visuals.selection.stroke = Stroke::new(1.0, pal.accent);

    let mut style = Style {
        visuals,
        ..Default::default()
    };
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    let theme = if dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.set_theme(theme);
    ctx.set_style_of(theme, style);
}

pub fn card_frame(pal: MudroomPalette) -> egui::Frame {
    egui::Frame::NONE
        .fill(pal.surface)
        .stroke(Stroke::new(1.0, pal.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel_luminance(c: Color32) -> f64 {
        fn channel(v: u8) -> f64 {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f64 {
        let la = rel_luminance(a);
        let lb = rel_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn border_strong_meets_wcag_1_4_11_non_text_contrast() {
        for pal in [MudroomPalette::dark(), MudroomPalette::light()] {
            for bg in [pal.bg, pal.surface, pal.soft] {
                let ratio = contrast_ratio(pal.border_strong, bg);
                assert!(
                    ratio >= 3.0,
                    "border_strong contrast {ratio:.2} < 3.0 against {bg:?}"
                );
            }
        }
        assert_eq!(theme_color_hex(true), "#0d1117");
        assert_eq!(theme_color_hex(false), "#f6f8fa");
    }
}
