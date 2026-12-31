use std::sync::Arc;
use std::time::Duration;

use egui::{Align, CornerRadius, Layout, ProgressBar, RichText, Stroke, Ui};
use mudroom_core::{CollisionPolicy, EndpointScheme, ResourcePreset, TransferMode};
use mudroom_ui_core::{
    EndpointHealthStatus, LayoutMode, MobileTab, PROGRESS_COALESCE_INTERVAL_MS, PlanRowAction,
    RouteBuilderState, TransportUiBackend, UiMode, UiState, endpoint_category,
    endpoint_scheme_label,
};

use crate::catalog_panel::{render_catalog_mobile_tabs, render_catalog_workspace};
use crate::theme::{MudroomPalette, apply_theme, card_frame};

const TEMPLATE_PRESETS: &[(&str, &str)] = &[
    ("{yyyy}", "{yyyy}"),
    ("{mm}", "{mm}"),
    ("{dd}", "{dd}"),
    ("{camera}", "{camera}"),
    ("{stem}", "{stem}"),
    ("{ext_lower}", "{ext_lower}"),
    ("{blake3_8}", "{blake3_8}"),
    ("{seq:04}", "{seq:04}"),
];

const DEST_QUICK_CHIPS: &[(&str, &str)] = &[
    ("SMB NAS", "smb://nas.local/photos"),
    ("SFTP NAS", "sftp://backup@nas.local/raw"),
    ("S3 / R2", "s3://mudroom-archive/2026"),
    ("GCS", "gs://mudroom-archive/2026"),
    ("Azure", "az://acct/raw/2026"),
    ("GDrive", "gdrive://my-drive/Mudroom"),
    ("Dropbox", "dropbox://root/Mudroom"),
    ("Box", "box://0/Mudroom"),
    ("OneDrive", "onedrive://me/Mudroom"),
    ("HTTPS", "https://media.example.com/ingest"),
];

/// Pure-Rust GPU UI application for Mudroom (`wgpu` native + `wasm32` PWA).
pub struct MudroomApp {
    pub state: UiState,
    backend: Box<dyn TransportUiBackend>,
    applied_dark_mode: Option<bool>,
    active_dest_idx: usize,
}

impl MudroomApp {
    pub fn new(backend: Box<dyn TransportUiBackend>) -> Self {
        let state = UiState::new(&*backend);
        Self {
            state,
            backend,
            applied_dark_mode: None,
            active_dest_idx: 0,
        }
    }

    pub fn new_with_ctx(ctx: &egui::Context, mut backend: Box<dyn TransportUiBackend>) -> Self {
        let repaint_ctx = ctx.clone();
        backend.set_repaint_callback(Arc::new(move || repaint_ctx.request_repaint()));
        let app = Self::new(backend);
        apply_theme(ctx, app.state.dark_mode);
        app
    }

    pub fn new_with_route(
        ctx: &egui::Context,
        route: RouteBuilderState,
        backend: Box<dyn TransportUiBackend>,
    ) -> Self {
        Self::new_with_route_and_catalog(ctx, route, None, backend)
    }

    pub fn new_with_route_and_catalog(
        ctx: &egui::Context,
        route: RouteBuilderState,
        catalog_path: Option<String>,
        mut backend: Box<dyn TransportUiBackend>,
    ) -> Self {
        let repaint_ctx = ctx.clone();
        backend.set_repaint_callback(Arc::new(move || repaint_ctx.request_repaint()));
        let mut state = UiState::from_route(route, &*backend);
        if let Some(path) = catalog_path.filter(|p| !p.trim().is_empty()) {
            state.catalog.catalog_path = path;
            state.ui_mode = UiMode::Catalog;
            state.request_load_catalog(&mut *backend, false);
        }
        apply_theme(ctx, state.dark_mode);
        Self {
            state,
            backend,
            applied_dark_mode: None,
            active_dest_idx: 0,
        }
    }

    /// Renders one complete UI frame into `ui` (also usable directly in headless frame tests).
    pub fn render_ui(&mut self, ui: &mut Ui) {
        if self.applied_dark_mode != Some(self.state.dark_mode) {
            apply_theme(ui.ctx(), self.state.dark_mode);
            self.applied_dark_mode = Some(self.state.dark_mode);
        }

        let width = ui.available_width();
        let height = ui.available_height();
        self.state.set_viewport_width(width);
        let short_height = height < 520.0;
        let wide_two_col = width >= 960.0;
        let pal = MudroomPalette::for_mode(self.state.dark_mode);

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(pal.bg).inner_margin(10.0))
            .show(ui, |ui| {
                if !short_height {
                    self.render_header(ui, pal);
                    ui.add_space(6.0);
                    if self.state.ui_mode == UiMode::Io
                        && let Some(err) = self.state.last_error.clone()
                    {
                        self.render_error_banner(ui, pal, &err);
                        ui.add_space(6.0);
                    }
                    if self.state.layout_mode.is_compact() {
                        match self.state.ui_mode {
                            UiMode::Io => self.render_mobile_tabs(ui, pal),
                            UiMode::Catalog => render_catalog_mobile_tabs(ui, &mut self.state, pal),
                        }
                        ui.add_space(6.0);
                    }
                }

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                        if short_height {
                            self.render_header(ui, pal);
                            ui.add_space(6.0);
                            if self.state.ui_mode == UiMode::Io
                                && let Some(err) = self.state.last_error.clone()
                            {
                                self.render_error_banner(ui, pal, &err);
                                ui.add_space(6.0);
                            }
                            if self.state.layout_mode.is_compact() {
                                match self.state.ui_mode {
                                    UiMode::Io => self.render_mobile_tabs(ui, pal),
                                    UiMode::Catalog => {
                                        render_catalog_mobile_tabs(ui, &mut self.state, pal);
                                    }
                                }
                                ui.add_space(6.0);
                            }
                        }

                        match self.state.ui_mode {
                            UiMode::Catalog => {
                                render_catalog_workspace(
                                    ui,
                                    &mut self.state,
                                    &mut *self.backend,
                                    pal,
                                );
                                if self.state.layout_mode.is_compact() {
                                    ui.add_space(56.0);
                                }
                            }
                            UiMode::Io => {
                                if self.state.layout_mode.is_compact() {
                                    match self.state.mobile_tab {
                                        MobileTab::Route => self.render_route_panel(ui, pal),
                                        MobileTab::Plan => self.render_plan_panel(ui, pal),
                                        MobileTab::Telemetry => {
                                            self.render_telemetry_panel(ui, pal);
                                        }
                                        MobileTab::Doctor => self.render_doctor_panel(ui, pal),
                                    }
                                    ui.add_space(56.0);
                                } else {
                                    self.render_route_panel(ui, pal);
                                    ui.add_space(8.0);
                                    self.render_plan_panel(ui, pal);
                                    ui.add_space(8.0);
                                    if wide_two_col {
                                        ui.columns(2, |cols| {
                                            self.render_telemetry_panel(&mut cols[0], pal);
                                            self.render_doctor_panel(&mut cols[1], pal);
                                        });
                                    } else {
                                        self.render_telemetry_panel(ui, pal);
                                        ui.add_space(8.0);
                                        self.render_doctor_panel(ui, pal);
                                    }
                                }
                            }
                        }
                    });
            });
    }

    fn render_header(&mut self, ui: &mut Ui, pal: MudroomPalette) {
        let min_h = self.state.layout_mode.button_min_height();
        let compact = self.state.layout_mode.is_compact();
        card_frame(pal).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Mudroom")
                        .strong()
                        .size(16.0)
                        .color(pal.accent),
                );
                for mode in UiMode::ALL {
                    let selected = self.state.ui_mode == mode;
                    if ui
                        .add_sized(
                            [78.0, min_h],
                            egui::Button::selectable(selected, RichText::new(mode.label()).strong()),
                        )
                        .clicked()
                    {
                        self.state.ui_mode = mode;
                    }
                }
                if !compact {
                    ui.separator();
                }

                if self.state.ui_mode == UiMode::Io {
                    // Copy vs Move selector
                    let mut mode = self.state.route.mode;
                    if ui
                        .add_sized(
                            [72.0, min_h],
                            egui::Button::selectable(mode == TransferMode::Copy, "Copy"),
                        )
                        .clicked()
                    {
                        mode = TransferMode::Copy;
                    }
                    if ui
                        .add_sized(
                            [72.0, min_h],
                            egui::Button::selectable(mode == TransferMode::Move, "Move"),
                        )
                        .clicked()
                    {
                        mode = TransferMode::Move;
                    }
                    if mode != self.state.route.mode {
                        self.state.set_mode(mode);
                    }

                    // Preset selector
                    let mut preset = self.state.route.preset;
                    egui::ComboBox::from_id_salt("preset_combo")
                        .selected_text(format!("Preset: {}", preset_label(preset)))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut preset,
                                ResourcePreset::Quiet,
                                "Quiet (32 MiB)",
                            );
                            ui.selectable_value(
                                &mut preset,
                                ResourcePreset::Balanced,
                                "Balanced (256 MiB)",
                            );
                            ui.selectable_value(
                                &mut preset,
                                ResourcePreset::Ludicrous,
                                "Ludicrous (512 MiB)",
                            );
                        });
                    if preset != self.state.route.preset {
                        self.state.set_preset(preset);
                    }

                    // Doctor status badge
                    let ready = self.state.doctor.ready_count;
                    let total = self.state.doctor.total_count;
                    let doc_color = if ready == total && total > 0 {
                        pal.ok
                    } else {
                        pal.warn
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("Doctor: {ready}/{total} Ready"))
                                    .color(doc_color),
                            )
                            .min_size(egui::vec2(0.0, if compact { min_h } else { 0.0 })),
                        )
                        .clicked()
                    {
                        self.state.refresh_doctor(&*self.backend);
                        if compact {
                            self.state.mobile_tab = MobileTab::Doctor;
                        }
                    }
                } else {
                    let cat_badge = if let Some(st) = &self.state.catalog.checkout_status {
                        st.badge_text()
                    } else if let Some(cid) = &self.state.catalog.catalog_id {
                        format!("{cid} ({})", self.state.catalog.facets.total_assets)
                    } else {
                        "Catalog Ready".to_owned()
                    };
                    ui.label(RichText::new(cat_badge).small().color(pal.muted));
                }

                // Layout & Theme controls
                let mode_tag = match self.state.layout_mode {
                    LayoutMode::Desktop => "Desktop",
                    LayoutMode::CompactMobile => "Mobile",
                };
                ui.label(RichText::new(mode_tag).small().color(pal.muted));
                let theme_label = if self.state.dark_mode { "Light" } else { "Dark" };
                if ui
                    .add(
                        egui::Button::new(theme_label)
                            .min_size(egui::vec2(0.0, if compact { min_h } else { 0.0 })),
                    )
                    .clicked()
                {
                    self.state.dark_mode = !self.state.dark_mode;
                }
            });

            if self.state.ui_mode == UiMode::Io && self.state.route.mode == TransferMode::Move
            {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Move mode: source removal is gated on blake3 commit across all destinations.")
                        .small()
                        .color(pal.warn),
                );
            }
        });
    }

    fn render_error_banner(&mut self, ui: &mut Ui, pal: MudroomPalette, err: &str) {
        egui::Frame::NONE
            .fill(pal.err.linear_multiply(0.16))
            .stroke(Stroke::new(1.0, pal.err))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(8.0)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(err).color(pal.err));
                    if ui.button("Dismiss").clicked() {
                        self.state.last_error = None;
                    }
                });
            });
    }

    fn render_mobile_tabs(&mut self, ui: &mut Ui, pal: MudroomPalette) {
        let min_h = self.state.layout_mode.button_min_height();
        card_frame(pal).show(ui, |ui| {
            ui.scope(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(4.0, 6.0);
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.columns(MobileTab::ALL.len(), |cols| {
                    for (i, tab) in MobileTab::ALL.iter().copied().enumerate() {
                        let selected = self.state.mobile_tab == tab;
                        let col_w = cols[i].available_width();
                        if cols[i]
                            .add_sized(
                                [col_w, min_h],
                                egui::Button::selectable(
                                    selected,
                                    RichText::new(tab.label()).size(12.5),
                                ),
                            )
                            .clicked()
                        {
                            self.state.mobile_tab = tab;
                        }
                    }
                });
            });
        });
    }

    fn render_route_panel(&mut self, ui: &mut Ui, pal: MudroomPalette) {
        let min_h = self.state.layout_mode.button_min_height();
        let compact = self.state.layout_mode.is_compact();

        card_frame(pal).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("1 -> N Route Builder").strong().size(14.0));
                if !self.backend.supports_live_transfer() {
                    ui.label(
                        RichText::new(
                            "PWA Preview Mode (connect a host daemon to execute transfers)",
                        )
                        .small()
                        .color(pal.warn),
                    );
                }
            });
            ui.add_space(4.0);

            // Source URI input + scheme badge
            ui.label(RichText::new("Source (1)").small().color(pal.muted));
            let mut src = self.state.route.source_input.clone();
            let input_h = if compact { min_h } else { 30.0 };
            ui.horizontal(|ui| {
                if let Ok(uri) = &self.state.validation.source {
                    scheme_pill(ui, pal, uri.scheme());
                }
                let w = ui.available_width().max(40.0);
                let edit = egui::TextEdit::singleline(&mut src)
                    .desired_width(w)
                    .align(egui::Align2::LEFT_CENTER)
                    .hint_text("file:///..., s3://..., smb://..., sftp://..., gdrive://...");
                if ui.add_sized([w, input_h], edit).changed() {
                    self.state.set_source(src);
                    self.state.refresh_doctor(&*self.backend);
                }
            });
            if let Err(err) = &self.state.validation.source {
                ui.label(RichText::new(err).small().color(pal.err));
            }

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Destinations ({} fan-out via MultiSink)",
                        self.state.route.dest_inputs.len()
                    ))
                    .small()
                    .color(pal.muted),
                );
                if ui
                    .add_sized([130.0, min_h], egui::Button::new("+ Add Destination"))
                    .clicked()
                {
                    self.state.add_destination(String::new());
                    self.active_dest_idx = self.state.route.dest_inputs.len().saturating_sub(1);
                    self.state.refresh_doctor(&*self.backend);
                }
            });

            if !self.state.route.dest_inputs.is_empty() {
                self.active_dest_idx = self
                    .active_dest_idx
                    .min(self.state.route.dest_inputs.len() - 1);
            } else {
                self.active_dest_idx = 0;
            }

            // Quick scheme template chips (edit/replace active destination row, or add if empty)
            ui.horizontal_wrapped(|ui| {
                let chip_prompt = if self.state.route.dest_inputs.is_empty() {
                    "Add scheme:".to_owned()
                } else {
                    format!("Row #{} scheme:", self.active_dest_idx + 1)
                };
                ui.label(RichText::new(chip_prompt).small().color(pal.muted));
                for (label, sample) in DEST_QUICK_CHIPS {
                    let chip = egui::Button::new(RichText::new(*label).small())
                        .min_size(egui::vec2(0.0, if compact { min_h } else { 22.0 }));
                    if ui.add(chip).clicked() {
                        if self.state.route.dest_inputs.is_empty() {
                            self.state.add_destination((*sample).to_owned());
                            self.active_dest_idx = 0;
                        } else {
                            self.state
                                .set_destination(self.active_dest_idx, (*sample).to_owned());
                        }
                        self.state.refresh_doctor(&*self.backend);
                    }
                }
            });

            // Destination rows
            let mut remove_idx = None;
            let dest_count = self.state.route.dest_inputs.len();
            let remove_btn_w = if compact { min_h } else { 28.0 };
            let scheme_combo_w = if compact { 82.0 } else { 116.0 };
            let row_btn_w = if compact { 32.0 } else { 28.0 };
            for idx in 0..dest_count {
                let mut val = self.state.route.dest_inputs[idx].clone();
                let valid = self.state.validation.destinations.get(idx).cloned();
                ui.horizontal(|ui| {
                    if dest_count > 1 {
                        let is_active = self.active_dest_idx == idx;
                        if ui
                            .add_sized(
                                [row_btn_w, input_h],
                                egui::Button::selectable(
                                    is_active,
                                    RichText::new(format!("#{}", idx + 1)).small(),
                                ),
                            )
                            .clicked()
                        {
                            self.active_dest_idx = idx;
                        }
                    }

                    let scheme_text = match &valid {
                        Some(Ok(uri)) if compact => endpoint_scheme_label(uri.scheme()).to_owned(),
                        Some(Ok(uri)) => format!(
                            "{} · {}",
                            endpoint_scheme_label(uri.scheme()),
                            endpoint_category(uri.scheme())
                        ),
                        _ => "Scheme".to_owned(),
                    };
                    let mut picked_sample: Option<&str> = None;
                    egui::ComboBox::from_id_salt(("dest_scheme_picker", idx))
                        .width(scheme_combo_w)
                        .selected_text(RichText::new(scheme_text).small())
                        .show_ui(ui, |ui| {
                            for (label, sample) in DEST_QUICK_CHIPS {
                                let selected = matches!(
                                    &valid,
                                    Some(Ok(uri))
                                        if sample
                                            .split_once("://")
                                            .and_then(|(s, _)| s.parse::<EndpointScheme>().ok())
                                            == Some(uri.scheme())
                                );
                                if ui.selectable_label(selected, *label).clicked() {
                                    picked_sample = Some(*sample);
                                }
                            }
                        });
                    if let Some(sample) = picked_sample {
                        self.active_dest_idx = idx;
                        self.state.set_destination(idx, sample.to_owned());
                        self.state.refresh_doctor(&*self.backend);
                        val = sample.to_owned();
                    }

                    let remove_reserve = if dest_count > 1 {
                        remove_btn_w + ui.spacing().item_spacing.x
                    } else {
                        0.0
                    };
                    let w = (ui.available_width() - remove_reserve).max(40.0);
                    let edit = ui.add_sized(
                        [w, input_h],
                        egui::TextEdit::singleline(&mut val)
                            .desired_width(w)
                            .align(egui::Align2::LEFT_CENTER)
                            .hint_text("Destination endpoint URI"),
                    );
                    if edit.gained_focus() {
                        self.active_dest_idx = idx;
                    }
                    if edit.changed() {
                        self.active_dest_idx = idx;
                        self.state.set_destination(idx, val);
                        self.state.refresh_doctor(&*self.backend);
                    }
                    if dest_count > 1
                        && ui
                            .add_sized([remove_btn_w, input_h], egui::Button::new("X"))
                            .clicked()
                    {
                        remove_idx = Some(idx);
                    }
                });
                if let Some(Err(err)) = valid {
                    ui.label(RichText::new(err).small().color(pal.err));
                }
            }
            if let Some(idx) = remove_idx {
                self.state.remove_destination(idx);
                if idx < self.active_dest_idx {
                    self.active_dest_idx -= 1;
                } else if self.active_dest_idx >= self.state.route.dest_inputs.len() {
                    self.active_dest_idx = self.state.route.dest_inputs.len().saturating_sub(1);
                }
                self.state.refresh_doctor(&*self.backend);
            }

            ui.add_space(6.0);
            // Throttle, Policy, Journal DB & Bearer Env controls
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("--max-mbps:").small().color(pal.muted));
                let mut mbps = self.state.route.max_mbps_input.clone();
                if ui
                    .add_sized(
                        [96.0, input_h],
                        egui::TextEdit::singleline(&mut mbps)
                            .desired_width(96.0)
                            .align(egui::Align2::LEFT_CENTER)
                            .hint_text("unbounded"),
                    )
                    .changed()
                {
                    self.state.set_max_mbps(mbps);
                }

                ui.label(RichText::new("--max-iops:").small().color(pal.muted));
                let mut iops = self.state.route.max_iops_input.clone();
                if ui
                    .add_sized(
                        [90.0, input_h],
                        egui::TextEdit::singleline(&mut iops)
                            .desired_width(90.0)
                            .align(egui::Align2::LEFT_CENTER)
                            .hint_text("unbounded"),
                    )
                    .changed()
                {
                    self.state.set_max_iops(iops);
                }

                let mut col = self.state.route.collision;
                egui::ComboBox::from_id_salt("collision_combo")
                    .selected_text(format!("Collision: {}", collision_label(col)))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut col,
                            CollisionPolicy::SkipIfSameHash,
                            "skip_if_same_hash",
                        );
                        ui.selectable_value(&mut col, CollisionPolicy::AutoSuffix, "auto_suffix");
                        ui.selectable_value(&mut col, CollisionPolicy::Overwrite, "overwrite");
                        ui.selectable_value(&mut col, CollisionPolicy::Fail, "fail");
                    });
                if col != self.state.route.collision {
                    self.state.set_collision(col);
                }

                if ui
                    .checkbox(&mut self.state.route.resume, "Resume")
                    .changed()
                {
                    self.state.route_dirty = true;
                }
                if ui
                    .checkbox(&mut self.state.route.probe_headers, "Probe EXIF")
                    .changed()
                {
                    self.state.route_dirty = true;
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Journal DB:").small().color(pal.muted));
                let mut db_path = self.state.route.db_path_input.clone();
                if ui
                    .add_sized(
                        [180.0, input_h],
                        egui::TextEdit::singleline(&mut db_path)
                            .desired_width(180.0)
                            .align(egui::Align2::LEFT_CENTER)
                            .hint_text("optional .mudroom.db"),
                    )
                    .changed()
                {
                    self.state.route_dirty = true;
                    self.state.route.db_path_input = db_path;
                }

                ui.label(RichText::new("HTTP Bearer Env:").small().color(pal.muted));
                let mut bearer = self
                    .state
                    .route
                    .bearer_token_env
                    .clone()
                    .unwrap_or_default();
                if ui
                    .add_sized(
                        [150.0, input_h],
                        egui::TextEdit::singleline(&mut bearer)
                            .desired_width(150.0)
                            .align(egui::Align2::LEFT_CENTER)
                            .hint_text("optional ENV_NAME"),
                    )
                    .changed()
                {
                    self.state.route_dirty = true;
                    let trimmed = bearer.trim();
                    self.state.route.bearer_token_env =
                        (!trimmed.is_empty()).then(|| trimmed.to_owned());
                    self.state.refresh_doctor(&*self.backend);
                }
            });

            if let Err(err) = &self.state.validation.max_mbps {
                ui.label(RichText::new(err).small().color(pal.err));
            }
            if let Err(err) = &self.state.validation.max_iops {
                ui.label(RichText::new(err).small().color(pal.err));
            }
            if let Some(err) = &self.state.validation.route_error {
                ui.label(RichText::new(err).small().color(pal.err));
            }

            ui.add_space(6.0);
            // Primary Actions
            let is_running = self.state.snapshot.state.is_active();
            let valid = self.state.validation.is_valid();
            let btn_w = if compact { ui.available_width() } else { 148.0 };
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        valid && !is_running,
                        egui::Button::new("Scan & Plan").min_size(egui::vec2(btn_w, min_h)),
                    )
                    .clicked()
                {
                    self.state.request_plan(&mut *self.backend);
                }

                let start_label = match self.state.route.mode {
                    TransferMode::Copy => "Start Copy",
                    TransferMode::Move => "Start Move",
                };
                if ui
                    .add_enabled(
                        valid && !is_running && self.backend.supports_live_transfer(),
                        egui::Button::new(RichText::new(start_label).strong())
                            .fill(pal.accent.linear_multiply(0.25))
                            .min_size(egui::vec2(btn_w, min_h)),
                    )
                    .clicked()
                {
                    self.state.request_start_transfer(&mut *self.backend);
                }

                if ui
                    .add_enabled(
                        is_running,
                        egui::Button::new(RichText::new("Cancel").color(pal.err))
                            .min_size(egui::vec2(100.0, min_h)),
                    )
                    .clicked()
                {
                    self.state.request_cancel(&mut *self.backend);
                }
            });
        });
    }

    fn render_plan_panel(&mut self, ui: &mut Ui, pal: MudroomPalette) {
        let min_h = self.state.layout_mode.button_min_height();
        let compact = self.state.layout_mode.is_compact();

        card_frame(pal).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Path Template & 0 ms Live Plan Preview")
                        .strong()
                        .size(14.0),
                );
                let src_tag = if self.state.using_sample_entries {
                    "sample entries"
                } else {
                    "live source scan"
                };
                ui.label(
                    RichText::new(format!("({src_tag})"))
                        .small()
                        .color(pal.muted),
                );
            });
            ui.add_space(4.0);

            let mut tpl = self.state.route.template_input.clone();
            let mut ign = self.state.route.ignore_input.clone();
            let input_h = if compact { min_h } else { 30.0 };
            if compact {
                ui.label(RichText::new("Template").small().color(pal.muted));
                let w = ui.available_width().max(40.0);
                if ui
                    .add_sized(
                        [w, input_h],
                        egui::TextEdit::singleline(&mut tpl)
                            .desired_width(w)
                            .align(egui::Align2::LEFT_CENTER),
                    )
                    .changed()
                {
                    self.state.set_template(tpl);
                }
                ui.label(RichText::new("Ignore globs").small().color(pal.muted));
                let w = ui.available_width().max(40.0);
                if ui
                    .add_sized(
                        [w, input_h],
                        egui::TextEdit::singleline(&mut ign)
                            .desired_width(w)
                            .align(egui::Align2::LEFT_CENTER),
                    )
                    .changed()
                {
                    self.state.set_ignore(ign);
                }
            } else {
                ui.columns(2, |cols| {
                    cols[0].label(RichText::new("Path Template").small().color(pal.muted));
                    let w0 = cols[0].available_width().max(40.0);
                    if cols[0]
                        .add_sized(
                            [w0, 30.0],
                            egui::TextEdit::singleline(&mut tpl).desired_width(w0),
                        )
                        .changed()
                    {
                        self.state.set_template(tpl);
                    }
                    cols[1].label(RichText::new("Ignore Globs").small().color(pal.muted));
                    let w1 = cols[1].available_width().max(40.0);
                    if cols[1]
                        .add_sized(
                            [w1, 30.0],
                            egui::TextEdit::singleline(&mut ign).desired_width(w1),
                        )
                        .changed()
                    {
                        self.state.set_ignore(ign);
                    }
                });
            }

            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Tokens:").small().color(pal.muted));
                for (label, tok) in TEMPLATE_PRESETS {
                    let chip = egui::Button::new(RichText::new(*label).small())
                        .min_size(egui::vec2(0.0, if compact { min_h } else { 22.0 }));
                    if ui.add(chip).clicked() {
                        let mut next = self.state.route.template_input.clone();
                        if !next.is_empty() && !next.ends_with('/') && !next.ends_with('.') {
                            let sep = if *tok == "{ext_lower}" { '.' } else { '/' };
                            next.push(sep);
                        }
                        next.push_str(tok);
                        self.state.set_template(next);
                    }
                }
            });

            if let Some(err) = &self.state.preview.error {
                ui.label(RichText::new(err).small().color(pal.err));
            } else {
                ui.label(
                    RichText::new(format!(
                        "Planned: {}  |  Ignored: {}  |  Seen: {}  |  Total: {}",
                        self.state.preview.planned_count,
                        self.state.preview.ignored_count,
                        self.state.preview.already_completed_count,
                        format_bytes(self.state.preview.total_known_bytes),
                    ))
                    .small()
                    .color(pal.muted),
                );
            }

            ui.add_space(4.0);
            if compact {
                for row in self.state.preview.rows.iter().take(50) {
                    egui::Frame::NONE
                        .fill(pal.soft)
                        .stroke(Stroke::new(1.0, pal.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(&row.source_key).monospace().strong());
                                ui.label(
                                    RichText::new(row.action.label())
                                        .small()
                                        .color(pal.plan_action_color(row.action)),
                                );
                            });
                            if let Some(first) = row.resolved_dests.first() {
                                ui.label(
                                    RichText::new(format!("-> {}", first.dest_key))
                                        .monospace()
                                        .small()
                                        .color(pal.muted),
                                );
                            }
                            if let Some(sz) = row.size_bytes {
                                ui.label(RichText::new(format_bytes(sz)).small().color(pal.muted));
                            }
                        });
                }
            } else {
                let avail = ui.available_width().max(640.0);
                let src_w = (avail * 0.32).max(200.0);
                let dst_w = (avail * 0.38).max(240.0);
                let size_w = 90.0;
                egui::ScrollArea::horizontal()
                    .id_salt("plan_preview_hscroll")
                    .show(ui, |ui| {
                        ui.set_min_width(avail);
                        egui::Grid::new("plan_preview_grid")
                            .num_columns(4)
                            .striped(true)
                            .min_col_width(size_w)
                            .spacing([16.0, 6.0])
                            .show(ui, |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(src_w, 18.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new("Source Key").strong().color(pal.muted),
                                        );
                                    },
                                );
                                ui.allocate_ui_with_layout(
                                    egui::vec2(dst_w, 18.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new("Resolved Destination")
                                                .strong()
                                                .color(pal.muted),
                                        );
                                    },
                                );
                                ui.label(RichText::new("Size").strong().color(pal.muted));
                                ui.label(RichText::new("Action").strong().color(pal.muted));
                                ui.end_row();

                                for row in self.state.preview.rows.iter().take(100) {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(src_w, 18.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&row.source_key).monospace(),
                                                )
                                                .wrap(),
                                            );
                                        },
                                    );
                                    let dest_str = match row.resolved_dests.first() {
                                        Some(d) if row.resolved_dests.len() > 1 => format!(
                                            "{} (+{} more)",
                                            d.dest_key,
                                            row.resolved_dests.len() - 1
                                        ),
                                        Some(d) => d.dest_key.to_string(),
                                        None => "-".to_owned(),
                                    };
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(dst_w, 18.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(dest_str).monospace(),
                                                )
                                                .wrap(),
                                            );
                                        },
                                    );
                                    ui.label(
                                        row.size_bytes.map_or_else(|| "-".to_owned(), format_bytes),
                                    );
                                    let act_txt = match row.action {
                                        PlanRowAction::Transfer if row.hash_pending => {
                                            format!(
                                                "Transfer ({} dests, +blake3)",
                                                row.resolved_dests.len()
                                            )
                                        }
                                        PlanRowAction::Transfer => {
                                            format!(
                                                "Transfer -> {} dest(s)",
                                                row.resolved_dests.len()
                                            )
                                        }
                                        other => other.label().to_owned(),
                                    };
                                    ui.label(
                                        RichText::new(act_txt)
                                            .color(pal.plan_action_color(row.action)),
                                    );
                                    ui.end_row();
                                }
                            });
                    });
            }
            let total_rows = self.state.preview.rows.len();
            let shown_cap = if compact { 50 } else { 100 };
            if total_rows > shown_cap {
                ui.label(
                    RichText::new(format!("Showing {shown_cap} of {total_rows} planned items"))
                        .small()
                        .color(pal.muted),
                );
            }
        });
    }

    fn render_telemetry_panel(&mut self, ui: &mut Ui, pal: MudroomPalette) {
        let snap = &self.state.snapshot;
        card_frame(pal).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Live 4-Pool Telemetry").strong().size(14.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(snap.state.label())
                            .strong()
                            .color(pal.run_state_color(snap.state)),
                    );
                });
            });
            ui.label(RichText::new(&snap.status_message).small().color(pal.muted));
            ui.add_space(4.0);

            if snap.lanes.is_empty() {
                ui.label(
                    RichText::new("No active lanes yet. Start a transfer to inspect live per-destination throughput.")
                        .small()
                        .color(pal.muted),
                );
            } else {
                for lane in &snap.lanes {
                    egui::Frame::NONE
                        .fill(pal.soft)
                        .stroke(Stroke::new(1.0, pal.border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if let Some(sc) = lane.scheme {
                                    scheme_pill(ui, pal, sc);
                                }
                                ui.label(RichText::new(&lane.dest_uri).monospace());
                                ui.label(
                                    RichText::new(lane.status.label())
                                        .small()
                                        .color(pal.lane_status_color(lane.status)),
                                );
                            });
                            let text = format!(
                                "{}/{} files  |  {:.1} MB/s  |  {} workers",
                                lane.files_done,
                                lane.files_total,
                                lane.throughput_mb_s,
                                lane.active_workers
                            );
                            ui.add(ProgressBar::new(lane.fraction()).text(text));
                            if let Some(err) = &lane.last_error {
                                let retry = if lane.retryable { "retryable" } else { "fatal" };
                                ui.label(
                                    RichText::new(format!("[{retry}] {err}"))
                                        .small()
                                        .color(pal.err),
                                );
                            }
                        });
                }
            }

            ui.add_space(6.0);
            let t = &snap.telemetry;
            ui.label(
                RichText::new(format!(
                    "SlabPool: {}/{} slabs ({} peak / {} budget) · reuse {} ({:.1}%)",
                    t.slab_in_use,
                    t.slab_total,
                    format_bytes(t.slab_peak_bytes),
                    format_bytes(t.slab_budget_bytes),
                    t.slab_reuses,
                    t.slab_reuse_pct
                ))
                .small()
                .monospace(),
            );
            ui.label(
                RichText::new(format!(
                    "Methods: copy_file_fast={} · StripedReader={} · Stream={} · Fallback={}",
                    t.kernel_copies, t.striped_reads, t.streamed_reads, t.buffered_fallbacks
                ))
                .small()
                .monospace()
                .color(pal.muted),
            );
            ui.label(
                RichText::new(format!(
                    "Limiter: {} granted · {} ops · {} waits",
                    format_bytes(t.bytes_granted),
                    t.ops_granted,
                    t.rate_waits
                ))
                .small()
                .monospace()
                .color(pal.muted),
            );

            if !snap.recent_errors.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new("Recent Errors").small().strong().color(pal.err));
                for err in &snap.recent_errors {
                    let tag = if err.retryable { "retryable" } else { "permanent" };
                    ui.label(
                        RichText::new(format!("• {} ({}): [{}] {}", err.source_key, err.dest_uri, tag, err.message))
                            .small()
                            .color(pal.err),
                    );
                }
            }
        });
    }

    fn render_doctor_panel(&mut self, ui: &mut Ui, pal: MudroomPalette) {
        let min_h = self.state.layout_mode.button_min_height();
        let compact = self.state.layout_mode.is_compact();
        card_frame(pal).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Doctor & Endpoint Health (Env Names Only)")
                        .strong()
                        .size(14.0),
                );
                let refresh_btn = egui::Button::new(RichText::new("Refresh").small())
                    .min_size(egui::vec2(0.0, if compact { min_h } else { 22.0 }));
                if ui.add(refresh_btn).clicked() {
                    self.state.refresh_doctor(&*self.backend);
                }
            });
            ui.add_space(4.0);

            for ep in &self.state.doctor.endpoints {
                egui::Frame::NONE
                    .fill(pal.soft)
                    .stroke(Stroke::new(1.0, pal.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(8.0)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(&ep.label).strong());
                            if let Some(sc) = ep.scheme {
                                scheme_pill(ui, pal, sc);
                            }
                            let icon = match ep.status {
                                EndpointHealthStatus::Ready => "READY",
                                EndpointHealthStatus::Warning => "WARN",
                                EndpointHealthStatus::MissingEnv => "MISSING ENV",
                                EndpointHealthStatus::InvalidUri => "INVALID URI",
                            };
                            ui.label(
                                RichText::new(icon)
                                    .small()
                                    .strong()
                                    .color(pal.health_color(ep.status)),
                            );
                        });
                        ui.label(RichText::new(&ep.uri).monospace().small());
                        ui.label(RichText::new(&ep.detail).small().color(pal.muted));
                        if !ep.env_vars.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                for var in &ep.env_vars {
                                    let c = if var.presence.is_present() {
                                        pal.ok
                                    } else {
                                        pal.muted
                                    };
                                    ui.label(
                                        RichText::new(format!(
                                            "{}:{}",
                                            var.name,
                                            var.presence.label()
                                        ))
                                        .monospace()
                                        .small()
                                        .color(c),
                                    );
                                }
                            });
                        }
                    });
            }
        });
    }
}

impl eframe::App for MudroomApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.state.poll_backend(&mut *self.backend);
        if self.state.snapshot.state.is_active() || self.state.catalog.busy {
            ctx.request_repaint_after(Duration::from_millis(PROGRESS_COALESCE_INTERVAL_MS));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_ui(ui);
        if self.state.snapshot.state.is_active() || self.state.catalog.busy {
            ui.ctx()
                .request_repaint_after(Duration::from_millis(PROGRESS_COALESCE_INTERVAL_MS));
        }
    }
}

fn scheme_pill(ui: &mut Ui, pal: MudroomPalette, scheme: EndpointScheme) {
    let label = format!(
        "{} · {}",
        endpoint_scheme_label(scheme),
        endpoint_category(scheme)
    );
    egui::Frame::NONE
        .fill(pal.accent.linear_multiply(0.15))
        .stroke(Stroke::new(1.0, pal.accent.linear_multiply(0.5)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(label).small().monospace().color(pal.accent));
        });
}

const fn preset_label(preset: ResourcePreset) -> &'static str {
    match preset {
        ResourcePreset::Quiet => "Quiet",
        ResourcePreset::Balanced => "Balanced",
        ResourcePreset::Ludicrous => "Ludicrous",
    }
}

const fn collision_label(col: CollisionPolicy) -> &'static str {
    match col {
        CollisionPolicy::SkipIfSameHash => "skip_if_same_hash",
        CollisionPolicy::AutoSuffix => "auto_suffix",
        CollisionPolicy::Overwrite => "overwrite",
        CollisionPolicy::Fail => "fail",
    }
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1_048_576.0;
    const GIB: f64 = 1_073_741_824.0;
    const KIB: f64 = 1_024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mudroom_ui_core::{
        DestLaneProgress, LaneStatus, PoolTelemetry, PreviewBackend, TransferErrorEntry,
        TransferRunState, TransferSnapshot,
    };

    #[test]
    fn headless_frame_renders_all_screen_types_without_panic_or_overflow() {
        let mut app = MudroomApp::new(Box::new(PreviewBackend::new()));
        app.state.snapshot = TransferSnapshot {
            job_id: 7,
            state: TransferRunState::Running,
            files_succeeded: 2,
            files_failed: 1,
            files_ignored: 1,
            files_total: 4,
            bytes_read: 91_000_000,
            total_bytes: 102_400_000,
            throughput_mb_s: 285.4,
            lanes: vec![
                DestLaneProgress {
                    dest_uri: "file:///Volumes/WorkNVMe/Raw".into(),
                    scheme: Some(EndpointScheme::File),
                    files_done: 3,
                    files_failed: 0,
                    files_total: 3,
                    bytes_written: 102_400_000,
                    bytes_total: 102_400_000,
                    throughput_mb_s: 1840.0,
                    active_workers: 0,
                    status: LaneStatus::Done,
                    last_error: None,
                    retryable: false,
                },
                DestLaneProgress {
                    dest_uri: "s3://mudroom-archive/2026".into(),
                    scheme: Some(EndpointScheme::S3),
                    files_done: 1,
                    files_failed: 1,
                    files_total: 3,
                    bytes_written: 46_200_000,
                    bytes_total: 102_400_000,
                    throughput_mb_s: 98.2,
                    active_workers: 2,
                    status: LaneStatus::PartialError,
                    last_error: Some("HTTP 429 throttled".into()),
                    retryable: true,
                },
            ],
            telemetry: PoolTelemetry {
                slab_size_bytes: 1 << 20,
                slab_total: 32,
                slab_in_use: 8,
                slab_budget_bytes: 256 << 20,
                slab_peak_bytes: 64 << 20,
                slab_reuses: 140,
                slab_reuse_pct: 94.5,
                kernel_copies: 3,
                striped_reads: 1,
                streamed_reads: 2,
                buffered_fallbacks: 0,
                bytes_granted: 102_400_000,
                ops_granted: 96,
                rate_waits: 2,
            },
            recent_errors: vec![TransferErrorEntry {
                source_key: "DCIM/100EOSR5/IMG_4820.CR3".into(),
                dest_uri: "s3://mudroom-archive/2026".into(),
                message: "HTTP 429 throttled".into(),
                retryable: true,
            }],
            status_message: "Transferring 3 file(s)...".into(),
        };
        let ctx = egui::Context::default();

        let screen_cases = [
            ("mobile-portrait-se", 375.0_f32, 667.0_f32, true),
            ("mobile-portrait-15", 390.0_f32, 844.0_f32, true),
            ("mobile-landscape", 844.0_f32, 390.0_f32, false),
            ("tablet-portrait", 768.0_f32, 1024.0_f32, false),
            ("tablet-landscape", 1024.0_f32, 768.0_f32, false),
            ("desktop-laptop", 1280.0_f32, 800.0_f32, false),
            ("desktop-wide", 1440.0_f32, 900.0_f32, false),
            ("desktop-ultrawide", 2560.0_f32, 1080.0_f32, false),
        ];

        for (label, w, h, expected_compact) in screen_cases {
            for dark in [true, false] {
                app.state.dark_mode = dark;
                let tabs = if expected_compact {
                    MobileTab::ALL.as_slice()
                } else {
                    &[MobileTab::Route]
                };
                for &tab in tabs {
                    app.state.mobile_tab = tab;
                    let mut min_x = f32::MAX;
                    let mut max_x = f32::MIN;
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(w, h),
                        )),
                        ..Default::default()
                    };
                    let mut output = ctx.run_ui(input, |ui| {
                        app.render_ui(ui);
                        let r = ui.min_rect();
                        min_x = r.min.x;
                        max_x = r.max.x;
                    });
                    output.textures_delta.clear();
                    assert_eq!(
                        app.state.layout_mode.is_compact(),
                        expected_compact,
                        "{label} compact mismatch"
                    );
                    assert!(
                        !output.shapes.is_empty(),
                        "{label} ({w}x{h}) emitted no shapes"
                    );
                    assert!(
                        min_x >= -0.5 && max_x <= w + 1.0,
                        "{label} ({w}x{h}, tab={tab:?}) overflowed horizontally: min_x={min_x}, max_x={max_x}"
                    );
                }
            }
        }
    }

    #[test]
    fn catalog_mode_renders_cleanly_across_desktop_tablet_and_mobile_viewports() {
        use mudroom_ui_core::{
            CatalogAssetRow, CatalogCheckoutMode, CatalogCheckoutUiStatus,
            CatalogConversionSummary, CatalogDiagnosticRow, CatalogFacetEntry, CatalogFacets,
            CatalogFidelityTier, CatalogJudgmentCallRow, CatalogLocationSummary, CatalogMobileTab,
            CatalogVariantSummary, UiMode,
        };

        let mut app = MudroomApp::new(Box::new(PreviewBackend::new()));
        app.state.ui_mode = UiMode::Catalog;
        app.state.catalog.catalog_path = "/Volumes/Archive/wedding.mudroom.cat.json".to_owned();
        app.state.catalog.catalog_id = Some("wedding-2026".to_owned());
        app.state.catalog.backend_label = Some("sqlite_fts5".to_owned());
        app.state.catalog.converter_open = true;
        app.state.catalog.sync_hub_uri = "s3://studio-archive/mudroom-hub".to_owned();
        app.state.catalog.checkout_status = Some(CatalogCheckoutUiStatus {
            catalog_id: "wedding-2026".to_owned(),
            source_kind: "checkout".to_owned(),
            mode: CatalogCheckoutMode::Offline,
            actor_id: Some("mbp-field".to_owned()),
            hub_uri: Some("s3://studio-archive/mudroom-hub".to_owned()),
            pending_local_events: 3,
            total_events: 42,
            assets: 2,
            collections: 1,
            cache_present: true,
        });
        app.state.catalog.facets = CatalogFacets {
            total_assets: 2,
            total_collections: 1,
            locations: vec![CatalogFacetEntry {
                name: "file:///Volumes/WorkNVMe".to_owned(),
                count: 2,
                online_count: 1,
            }],
            tags: vec![CatalogFacetEntry {
                name: "Trip|Japan|Kyoto".to_owned(),
                count: 2,
                online_count: 2,
            }],
            collections: vec![CatalogFacetEntry {
                name: "Selects".to_owned(),
                count: 1,
                online_count: 1,
            }],
        };
        let row = CatalogAssetRow {
            asset_id: "aa".repeat(32),
            short_id: "aaaaaaaa".to_owned(),
            filenames: vec!["IMG_0001.CR3".to_owned()],
            primary_filename: "IMG_0001.CR3".to_owned(),
            title: Some("Kyoto Dawn".to_owned()),
            description: Some("Sunrise over temple".to_owned()),
            rating: 5,
            flag: "pick".to_owned(),
            color_label: Some("Blue".to_owned()),
            tags: vec!["Trip|Japan|Kyoto".to_owned()],
            collections: vec!["Selects".to_owned()],
            locations: vec![
                CatalogLocationSummary {
                    endpoint: "file:///Volumes/WorkNVMe".to_owned(),
                    rel_path: "2026/IMG_0001.CR3".to_owned(),
                    present: true,
                    raw: "file:///Volumes/WorkNVMe/2026/IMG_0001.CR3".to_owned(),
                    location_id: None,
                    role: None,
                    trust: None,
                },
                CatalogLocationSummary {
                    endpoint: "smb://nas.local/raw".to_owned(),
                    rel_path: "2026/IMG_0001.CR3".to_owned(),
                    present: false,
                    raw: "smb://nas.local/raw/2026/IMG_0001.CR3".to_owned(),
                    location_id: None,
                    role: None,
                    trust: None,
                },
            ],
            has_known_original: true,
            is_reachable_here: true,
            distinct_non_dead_copies: 2,
            min_copies: 1,
            variants: vec![CatalogVariantSummary {
                variant_id: "master".to_owned(),
                name: Some("Master".to_owned()),
                is_master: true,
                look_profile_id: None,
                edit_summary: Some("EV +0.50".to_owned()),
            }],
            variant_conflicts: Vec::new(),
            camera_make: Some("Canon".to_owned()),
            camera_model: Some("EOS R5".to_owned()),
            lens: Some("RF 28-70mm F2".to_owned()),
            capture_time: Some("2026-12-30T06:00:00Z".to_owned()),
            format: Some("CR3".to_owned()),
            byte_len: Some(42_000_000),
            score: 0.0,
        };
        app.state.catalog.selected_asset_id = Some(row.asset_id.clone());
        app.state.catalog.hits = vec![row];
        app.state.catalog.last_report = Some(CatalogConversionSummary {
            source_format: "lightroom".to_owned(),
            target_format: "capture_one".to_owned(),
            catalog_id: "wedding-2026".to_owned(),
            dry_run: true,
            assets_processed: 2,
            assets_created: 2,
            assets_updated: 0,
            assets_skipped: 0,
            collections_processed: 1,
            sidecars_written: 2,
            lossless_count: 5,
            approximate_count: 2,
            passthrough_count: 1,
            diagnostics: vec![
                CatalogDiagnosticRow {
                    direction: "import".to_owned(),
                    tier: CatalogFidelityTier::Lossless,
                    field: "xmp:Rating".to_owned(),
                    asset_id: Some("aaaaaaaa".to_owned()),
                    path: Some("IMG_0001.CR3".to_owned()),
                    message: "exact 5-star rating mapped".to_owned(),
                },
                CatalogDiagnosticRow {
                    direction: "export".to_owned(),
                    tier: CatalogFidelityTier::Approximate,
                    field: "crs:Exposure2012".to_owned(),
                    asset_id: Some("aaaaaaaa".to_owned()),
                    path: None,
                    message: "parametric EV mapped approximately".to_owned(),
                },
            ],
            judgment_calls: vec![CatalogJudgmentCallRow {
                topic: "color_labels".to_owned(),
                policy_choice: "canonical_vocabulary".to_owned(),
                fidelity: CatalogFidelityTier::Approximate,
                note: "5-color Lightroom labels mapped to canonical palette".to_owned(),
            }],
            conflicts: Vec::new(),
            warnings: Vec::new(),
        });

        let ctx = egui::Context::default();
        let screen_cases = [
            ("mobile-portrait-se", 375.0_f32, 667.0_f32, true),
            ("mobile-portrait-15", 390.0_f32, 844.0_f32, true),
            ("mobile-landscape", 844.0_f32, 390.0_f32, false),
            ("tablet-portrait", 768.0_f32, 1024.0_f32, false),
            ("tablet-landscape", 1024.0_f32, 768.0_f32, false),
            ("desktop-laptop", 1280.0_f32, 800.0_f32, false),
            ("desktop-wide", 1440.0_f32, 900.0_f32, false),
            ("desktop-ultrawide", 2560.0_f32, 1080.0_f32, false),
        ];

        for (label, w, h, expected_compact) in screen_cases {
            for dark in [true, false] {
                app.state.dark_mode = dark;
                let tabs = if expected_compact {
                    CatalogMobileTab::ALL.as_slice()
                } else {
                    &[CatalogMobileTab::Browse]
                };
                for &tab in tabs {
                    app.state.catalog_mobile_tab = tab;
                    let mut min_x = f32::MAX;
                    let mut max_x = f32::MIN;
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(w, h),
                        )),
                        ..Default::default()
                    };
                    let mut output = ctx.run_ui(input, |ui| {
                        app.render_ui(ui);
                        let r = ui.min_rect();
                        min_x = r.min.x;
                        max_x = r.max.x;
                    });
                    output.textures_delta.clear();
                    assert_eq!(
                        app.state.layout_mode.is_compact(),
                        expected_compact,
                        "{label} compact mismatch"
                    );
                    assert!(
                        !output.shapes.is_empty(),
                        "{label} ({w}x{h}) emitted no shapes"
                    );
                    assert!(
                        min_x >= -0.5 && max_x <= w + 1.0,
                        "{label} ({w}x{h}, catalog_tab={tab:?}) overflowed horizontally: min_x={min_x}, max_x={max_x}"
                    );
                }
            }
        }
    }

    #[test]
    fn catalog_truncation_indicators_and_dsl_hint_render() {
        use mudroom_ui_core::{
            CatalogAssetRow, CatalogConversionSummary, CatalogDiagnosticRow, CatalogFacetEntry,
            CatalogFidelityTier,
        };

        let mut app = MudroomApp::new(Box::new(PreviewBackend::new()));
        app.state.ui_mode = UiMode::Catalog;
        app.state.catalog.query = "rating:>=".to_owned();
        app.state.catalog.converter_open = true;
        app.state.catalog.total_hits = Some(250);
        for i in 0..36 {
            app.state.catalog.facets.locations.push(CatalogFacetEntry {
                name: format!("file:///loc/{i}"),
                count: 1,
                online_count: 1,
            });
            app.state.catalog.facets.tags.push(CatalogFacetEntry {
                name: format!("Tag|{i}"),
                count: 1,
                online_count: 1,
            });
            app.state
                .catalog
                .facets
                .collections
                .push(CatalogFacetEntry {
                    name: format!("Col {i}"),
                    count: 1,
                    online_count: 1,
                });
        }
        for i in 0..205 {
            app.state.catalog.hits.push(CatalogAssetRow {
                asset_id: format!("{i:064x}"),
                short_id: format!("{i:08x}"),
                filenames: vec![format!("IMG_{i:04}.CR3")],
                primary_filename: format!("IMG_{i:04}.CR3"),
                title: None,
                description: None,
                rating: 4,
                flag: "pick".to_owned(),
                color_label: None,
                tags: Vec::new(),
                collections: Vec::new(),
                locations: Vec::new(),
                has_known_original: false,
                is_reachable_here: false,
                distinct_non_dead_copies: 0,
                min_copies: 1,
                variants: Vec::new(),
                variant_conflicts: Vec::new(),
                camera_make: None,
                camera_model: None,
                lens: None,
                capture_time: None,
                format: None,
                byte_len: None,
                score: 0.0,
            });
        }
        app.state.catalog.last_report = Some(CatalogConversionSummary {
            source_format: "canonical".to_owned(),
            target_format: "xmp".to_owned(),
            catalog_id: "cap-test".to_owned(),
            dry_run: true,
            assets_processed: 120,
            assets_created: 0,
            assets_updated: 0,
            assets_skipped: 0,
            collections_processed: 0,
            sidecars_written: 0,
            lossless_count: 120,
            approximate_count: 0,
            passthrough_count: 0,
            diagnostics: (0..105)
                .map(|i| CatalogDiagnosticRow {
                    direction: "export".to_owned(),
                    tier: CatalogFidelityTier::Lossless,
                    field: format!("f{i}"),
                    asset_id: None,
                    path: None,
                    message: "ok".to_owned(),
                })
                .collect(),
            judgment_calls: Vec::new(),
            conflicts: Vec::new(),
            warnings: Vec::new(),
        });

        let mut texts = Vec::new();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 3600.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            app.render_ui(ui);
        });
        for shape in &output.shapes {
            if let egui::epaint::Shape::Text(t) = &shape.shape {
                texts.push(t.galley.text().to_owned());
            }
        }
        output.textures_delta.clear();
        let joined = texts.join("\n");
        assert!(
            joined.contains("Showing 24 of 36 locations"),
            "missing loc cap: {joined}"
        );
        assert!(
            joined.contains("Showing 32 of 36 tags"),
            "missing tag cap: {joined}"
        );
        assert!(
            joined.contains("Showing 32 of 36 collections"),
            "missing col cap: {joined}"
        );
        assert!(
            joined.contains("Showing 200 of 250 assets"),
            "missing asset cap: {joined}"
        );
        assert!(
            joined.contains("Showing 100 of 120 diagnostics"),
            "missing diag cap: {joined}"
        );
        assert!(
            joined.contains("query parse error"),
            "missing inline DSL parse error: {joined}"
        );
    }

    #[test]
    fn io_destination_textedit_fills_row_and_quick_chips_replace_active() {
        let mut app = MudroomApp::new(Box::new(PreviewBackend::new()));
        app.state.ui_mode = UiMode::Io;
        app.state.set_source("file:///tmp/test-card".to_owned());
        app.state.add_destination("file:///tmp/test-raw".to_owned());
        app.state
            .add_destination("smb://nas.local/photos".to_owned());
        app.state
            .add_destination("s3://mudroom-archive/2026".to_owned());
        assert_eq!(app.state.route.dest_inputs.len(), 3);

        for (vw, vh, min_expected_w) in [
            (375.0, 667.0, 100.0),
            (390.0, 844.0, 100.0),
            (1440.0, 900.0, 900.0),
        ] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(vw, vh),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                app.render_ui(ui);
            });
            let mut text_pos = None;
            let mut rect_candidates = Vec::new();
            for clipped in &output.shapes {
                match &clipped.shape {
                    egui::epaint::Shape::Text(t)
                        if t.galley.text().contains("file:///tmp/test-raw") =>
                    {
                        text_pos = Some(t.pos);
                    }
                    egui::epaint::Shape::Rect(r) if r.rect.height() <= 46.0 => {
                        rect_candidates.push(r.rect);
                    }
                    _ => {}
                }
            }
            output.textures_delta.clear();
            let pos = text_pos.expect("destination URI text should render");
            let edit_rect = rect_candidates
                .into_iter()
                .filter(|r| r.contains(pos + egui::vec2(4.0, 4.0)))
                .max_by(|a, b| a.width().total_cmp(&b.width()))
                .expect("destination TextEdit rect should exist");
            assert!(
                edit_rect.width() >= min_expected_w,
                "at {vw}x{vh}, destination TextEdit width {} < {min_expected_w}",
                edit_rect.width()
            );
        }

        // Clicking an S3 quick chip with active_dest_idx = 1 replaces row #2 instead of appending.
        app.active_dest_idx = 1;
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440.0, 900.0));
        let mut s3_pos = None;
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.render_ui(ui),
        );
        for clipped in &out1.shapes {
            if let egui::epaint::Shape::Text(t) = &clipped.shape
                && t.galley.text() == "S3 / R2"
            {
                s3_pos = Some(t.pos + egui::vec2(6.0, 6.0));
                break;
            }
        }
        out1.textures_delta.clear();
        let click_pos = s3_pos.expect("S3 quick chip should render");

        for pressed in [true, false] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(click_pos),
                        egui::Event::PointerButton {
                            pos: click_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| app.render_ui(ui),
            );
            out.textures_delta.clear();
        }
        assert_eq!(app.state.route.dest_inputs.len(), 3);
        assert!(
            app.state.route.dest_inputs[1].starts_with("s3://"),
            "expected row #2 replaced with s3://, got {:?}",
            app.state.route.dest_inputs
        );
    }
}
