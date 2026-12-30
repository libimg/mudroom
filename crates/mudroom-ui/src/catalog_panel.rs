use egui::{CornerRadius, RichText, Stroke, Ui};
use mudroom_ui_core::{
    CatalogAssetRow, CatalogFidelityTier, CatalogFormatUi, CatalogMobileTab, TransportUiBackend,
    UiState,
};

use crate::theme::{MudroomPalette, card_frame};

pub fn render_catalog_mobile_tabs(ui: &mut Ui, state: &mut UiState, pal: MudroomPalette) {
    let min_h = state.layout_mode.button_min_height();
    card_frame(pal).show(ui, |ui| {
        ui.scope(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(4.0, 6.0);
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.columns(CatalogMobileTab::ALL.len(), |cols| {
                for (i, tab) in CatalogMobileTab::ALL.iter().copied().enumerate() {
                    let selected = state.catalog_mobile_tab == tab;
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
                        state.catalog_mobile_tab = tab;
                    }
                }
            });
        });
    });
}

pub fn render_catalog_workspace(
    ui: &mut Ui,
    state: &mut UiState,
    backend: &mut dyn TransportUiBackend,
    pal: MudroomPalette,
) {
    let width = ui.available_width();
    let compact = state.layout_mode.is_compact();

    render_checkout_sync_bar(ui, state, backend, pal);
    ui.add_space(8.0);

    if compact {
        match state.catalog_mobile_tab {
            CatalogMobileTab::Browse => {
                render_search_bar(ui, state, backend, pal);
                ui.add_space(8.0);
                render_asset_grid(ui, state, pal, true);
            }
            CatalogMobileTab::Facets => {
                render_search_bar(ui, state, backend, pal);
                ui.add_space(8.0);
                render_facets_panel(ui, state, backend, pal);
            }
            CatalogMobileTab::Inspect => {
                render_asset_inspector(ui, state, pal);
            }
            CatalogMobileTab::Convert => {
                render_converter_drawer(ui, state, backend, pal);
            }
        }
        return;
    }

    if width >= 1000.0 {
        ui.columns(3, |cols| {
            render_facets_panel(&mut cols[0], state, backend, pal);
            render_search_bar(&mut cols[1], state, backend, pal);
            cols[1].add_space(8.0);
            render_asset_grid(&mut cols[1], state, pal, false);
            render_asset_inspector(&mut cols[2], state, pal);
        });
    } else {
        // Tablet portrait / mobile landscape (720..1000 px): 2 columns + inspector below.
        ui.columns(2, |cols| {
            render_facets_panel(&mut cols[0], state, backend, pal);
            render_search_bar(&mut cols[1], state, backend, pal);
            cols[1].add_space(8.0);
            render_asset_grid(&mut cols[1], state, pal, false);
        });
        ui.add_space(8.0);
        render_asset_inspector(ui, state, pal);
    }

    if state.catalog.converter_open {
        ui.add_space(8.0);
        render_converter_drawer(ui, state, backend, pal);
    }
}

fn render_checkout_sync_bar(
    ui: &mut Ui,
    state: &mut UiState,
    backend: &mut dyn TransportUiBackend,
    pal: MudroomPalette,
) {
    let compact = state.layout_mode.is_compact();
    let min_h = state.layout_mode.button_min_height();
    let input_h = if compact { min_h } else { 30.0 };

    card_frame(pal).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Catalog Checkout & Sync").strong().size(14.0));

            if let Some(st) = &state.catalog.checkout_status {
                let badge = st.badge_text();
                let color = pal.checkout_mode_color(st.mode, st.pending_local_events);
                egui::Frame::NONE
                    .fill(color.linear_multiply(0.18))
                    .stroke(Stroke::new(1.0, color))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(RichText::new(badge).small().strong().color(color));
                    });
            } else if let Some(cid) = &state.catalog.catalog_id {
                ui.label(
                    RichText::new(format!(
                        "{cid} · {} assets",
                        state.catalog.facets.total_assets
                    ))
                    .small()
                    .color(pal.ok),
                );
            }

            if !compact {
                let conv_label = if state.catalog.converter_open {
                    "Hide Converter"
                } else {
                    "Converter"
                };
                if ui
                    .add(
                        egui::Button::selectable(state.catalog.converter_open, conv_label)
                            .min_size(egui::vec2(0.0, 24.0)),
                    )
                    .clicked()
                {
                    state.catalog.converter_open = !state.catalog.converter_open;
                }
            }
        });

        ui.add_space(4.0);

        // Catalog path + Load buttons
        ui.horizontal_wrapped(|ui| {
            let path_w = if compact {
                ui.available_width().max(60.0)
            } else {
                ui.available_width().clamp(160.0, 340.0)
            };
            let edit = ui.add_sized(
                [path_w, input_h],
                egui::TextEdit::singleline(&mut state.catalog.catalog_path)
                    .desired_width(path_w)
                    .hint_text("Catalog file, checkout dir, or .lrcat/.cocatalogdb/.xmp"),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

            let load_btn = egui::Button::new(RichText::new("Load").strong())
                .fill(pal.accent.linear_multiply(0.24))
                .min_size(egui::vec2(76.0, min_h));
            if (ui.add_enabled(!state.catalog.busy, load_btn).clicked() || enter)
                && !state.catalog.busy
            {
                state.request_load_catalog(backend, false);
            }

            if ui
                .add_enabled(
                    !state.catalog.busy,
                    egui::Button::new("Rebuild Cache").min_size(egui::vec2(0.0, min_h)),
                )
                .clicked()
            {
                state.request_load_catalog(backend, true);
            }
        });

        ui.add_space(4.0);

        // Hub URI + pg_password_env + Sync button
        ui.horizontal_wrapped(|ui| {
            let hub_w = if compact {
                ui.available_width().max(60.0)
            } else {
                ui.available_width().clamp(160.0, 320.0)
            };
            ui.add_sized(
                [hub_w, input_h],
                egui::TextEdit::singleline(&mut state.catalog.sync_hub_uri)
                    .desired_width(hub_w)
                    .hint_text("Hub URI (postgres://... or file:///... / s3://...)"),
            );

            let env_w = if compact {
                ui.available_width().max(60.0)
            } else {
                160.0
            };
            ui.add_sized(
                [env_w, input_h],
                egui::TextEdit::singleline(&mut state.catalog.pg_password_env)
                    .desired_width(env_w)
                    .hint_text("--pg-password-env"),
            );

            if ui
                .add_enabled(
                    !state.catalog.busy,
                    egui::Button::new("Sync").min_size(egui::vec2(76.0, min_h)),
                )
                .clicked()
            {
                state.request_sync_catalog(backend);
            }
        });

        if !state.catalog.status_message.is_empty() {
            ui.add_space(2.0);
            ui.label(
                RichText::new(&state.catalog.status_message)
                    .small()
                    .color(pal.muted),
            );
        }

        if let Some(err) = state.catalog.last_error.clone() {
            ui.add_space(4.0);
            egui::Frame::NONE
                .fill(pal.err.linear_multiply(0.16))
                .stroke(Stroke::new(1.0, pal.err))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(8.0)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&err).small().color(pal.err));
                        if ui.button("Dismiss").clicked() {
                            state.catalog.last_error = None;
                        }
                    });
                });
        }
    });
}

fn render_search_bar(
    ui: &mut Ui,
    state: &mut UiState,
    backend: &mut dyn TransportUiBackend,
    pal: MudroomPalette,
) {
    let compact = state.layout_mode.is_compact();
    let min_h = state.layout_mode.button_min_height();
    let input_h = if compact { min_h } else { 30.0 };

    card_frame(pal).show(ui, |ui| {
        let mut trigger_search = false;

        ui.horizontal_wrapped(|ui| {
            let search_w = if compact {
                ui.available_width().max(60.0)
            } else {
                (ui.available_width() - 90.0).max(120.0)
            };
            let edit = ui.add_sized(
                [search_w, input_h],
                egui::TextEdit::singleline(&mut state.catalog.query)
                    .desired_width(search_w)
                    .hint_text("Search DSL: rating:>=4 flag:pick camera:fuji iso:100..<1600 near:lat,lon:10km person:Alice"),
            );
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                trigger_search = true;
            }
            if ui
                .add_enabled(
                    !state.catalog.busy,
                    egui::Button::new("Search").min_size(egui::vec2(76.0, min_h)),
                )
                .clicked()
            {
                trigger_search = true;
            }
        });

        if let Some(parse_err) = state.catalog.query_parse_error() {
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(RichText::new(parse_err).monospace().small().color(pal.err)).wrap(),
            );
        }

        ui.add_space(4.0);
        ui.add_enabled_ui(!state.catalog.busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                let prev_rating = state.catalog.min_rating;
                let rating_text = match state.catalog.min_rating {
                    None => "Rating: All".to_owned(),
                    Some(-1) => "Rating: >= -1 (All+Rej)".to_owned(),
                    Some(r) => format!("Rating: >= {r}★"),
                };
                egui::ComboBox::from_id_salt("catalog_min_rating")
                    .selected_text(rating_text)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut state.catalog.min_rating, None, "All");
                        for r in -1_i8..=5_i8 {
                            let lbl = match r {
                                -1 => "-1 (Rejected+)".to_owned(),
                                0 => "0 (Unrated+)".to_owned(),
                                v => format!("{v}★+"),
                            };
                            ui.selectable_value(&mut state.catalog.min_rating, Some(r), lbl);
                        }
                    });
                if state.catalog.min_rating != prev_rating {
                    trigger_search = true;
                }

                let prev_flag = state.catalog.selected_flag.clone();
                let flag_label = state
                    .catalog
                    .selected_flag
                    .as_deref()
                    .map_or("Flag: Any", |f| match f {
                        "pick" => "Flag: Pick",
                        "reject" => "Flag: Reject",
                        _ => "Flag: None",
                    });
                egui::ComboBox::from_id_salt("catalog_flag_filter")
                    .selected_text(flag_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut state.catalog.selected_flag, None, "Any");
                        ui.selectable_value(
                            &mut state.catalog.selected_flag,
                            Some("pick".to_owned()),
                            "Pick",
                        );
                        ui.selectable_value(
                            &mut state.catalog.selected_flag,
                            Some("reject".to_owned()),
                            "Reject",
                        );
                        ui.selectable_value(
                            &mut state.catalog.selected_flag,
                            Some("none".to_owned()),
                            "Unflagged",
                        );
                    });
                if state.catalog.selected_flag != prev_flag {
                    trigger_search = true;
                }

                if (state.catalog.selected_location.is_some()
                    || state.catalog.selected_tag.is_some()
                    || state.catalog.selected_collection.is_some()
                    || state.catalog.min_rating.is_some()
                    || state.catalog.selected_flag.is_some()
                    || !state.catalog.query.trim().is_empty())
                    && ui
                        .add(egui::Button::new("Clear Filters").min_size(egui::vec2(0.0, min_h)))
                        .clicked()
                {
                    state.catalog.clear_filters();
                    trigger_search = true;
                }
            });
        });

        // Active facet chips
        let mut active_chips = Vec::new();
        if let Some(loc) = &state.catalog.selected_location {
            active_chips.push(format!("Loc: {loc}"));
        }
        if let Some(tag) = &state.catalog.selected_tag {
            active_chips.push(format!("Tag: {tag}"));
        }
        if let Some(col) = &state.catalog.selected_collection {
            active_chips.push(format!("Col: {col}"));
        }
        if !active_chips.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for chip in active_chips {
                    ui.label(RichText::new(chip).small().color(pal.accent));
                }
            });
        }

        if trigger_search && !state.catalog.busy {
            state.request_search_catalog(backend);
        }
    });
}

fn render_facets_panel(
    ui: &mut Ui,
    state: &mut UiState,
    backend: &mut dyn TransportUiBackend,
    pal: MudroomPalette,
) {
    let min_h = if state.layout_mode.is_compact() {
        state.layout_mode.button_min_height()
    } else {
        22.0
    };
    let mut trigger_search = false;

    let mut next_loc: Option<Option<String>> = None;
    let mut next_tag: Option<Option<String>> = None;
    let mut next_col: Option<Option<String>> = None;

    card_frame(pal).show(ui, |ui| {
        ui.label(RichText::new("3-Way Facets").strong().size(14.0));
        ui.label(
            RichText::new(format!(
                "{} assets · {} collections",
                state.catalog.facets.total_assets, state.catalog.facets.total_collections
            ))
            .small()
            .color(pal.muted),
        );
        ui.add_space(6.0);

        ui.add_enabled_ui(!state.catalog.busy, |ui| {
            // 1. Locations
            ui.label(RichText::new("Locations").strong().small().color(pal.muted));
            let locs = &state.catalog.facets.locations;
            if locs.is_empty() {
                ui.label(RichText::new("None").small().color(pal.muted));
            } else {
                const LOC_CAP: usize = 24;
                for entry in locs.iter().take(LOC_CAP) {
                    let selected = state.catalog.selected_location.as_deref() == Some(&entry.name);
                    let label = format!(
                        "{} ({}/{} online)",
                        entry.name, entry.online_count, entry.count
                    );
                    let btn = egui::Button::selectable(selected, RichText::new(label).small())
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .min_size(egui::vec2(ui.available_width().min(280.0), min_h));
                    if ui.add(btn).clicked() {
                        next_loc = Some((!selected).then(|| entry.name.clone()));
                        trigger_search = true;
                    }
                }
                if locs.len() > LOC_CAP {
                    ui.label(
                        RichText::new(format!("Showing {LOC_CAP} of {} locations", locs.len()))
                            .small()
                            .color(pal.muted),
                    );
                }
            }

            ui.add_space(6.0);
            // 2. Hierarchical Tags
            ui.label(
                RichText::new("Tags (Hierarchical)")
                    .strong()
                    .small()
                    .color(pal.muted),
            );
            let tags = &state.catalog.facets.tags;
            if tags.is_empty() {
                ui.label(RichText::new("None").small().color(pal.muted));
            } else {
                const TAG_CAP: usize = 32;
                for entry in tags.iter().take(TAG_CAP) {
                    let selected = state.catalog.selected_tag.as_deref() == Some(&entry.name);
                    let label = format!("{} ({})", entry.name, entry.count);
                    let btn = egui::Button::selectable(selected, RichText::new(label).small())
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .min_size(egui::vec2(ui.available_width().min(280.0), min_h));
                    if ui.add(btn).clicked() {
                        next_tag = Some((!selected).then(|| entry.name.clone()));
                        trigger_search = true;
                    }
                }
                if tags.len() > TAG_CAP {
                    ui.label(
                        RichText::new(format!("Showing {TAG_CAP} of {} tags", tags.len()))
                            .small()
                            .color(pal.muted),
                    );
                }
            }

            ui.add_space(6.0);
            // 3. Collections
            ui.label(
                RichText::new("Collections")
                    .strong()
                    .small()
                    .color(pal.muted),
            );
            let cols = &state.catalog.facets.collections;
            if cols.is_empty() {
                ui.label(RichText::new("None").small().color(pal.muted));
            } else {
                const COL_CAP: usize = 32;
                for entry in cols.iter().take(COL_CAP) {
                    let selected =
                        state.catalog.selected_collection.as_deref() == Some(&entry.name);
                    let label = format!("{} ({})", entry.name, entry.count);
                    let btn = egui::Button::selectable(selected, RichText::new(label).small())
                        .wrap_mode(egui::TextWrapMode::Truncate)
                        .min_size(egui::vec2(ui.available_width().min(280.0), min_h));
                    if ui.add(btn).clicked() {
                        next_col = Some((!selected).then(|| entry.name.clone()));
                        trigger_search = true;
                    }
                }
                if cols.len() > COL_CAP {
                    ui.label(
                        RichText::new(format!("Showing {COL_CAP} of {} collections", cols.len()))
                            .small()
                            .color(pal.muted),
                    );
                }
            }
        });
    });

    if let Some(v) = next_loc {
        state.catalog.selected_location = v;
    }
    if let Some(v) = next_tag {
        state.catalog.selected_tag = v;
    }
    if let Some(v) = next_col {
        state.catalog.selected_collection = v;
    }

    if trigger_search && !state.catalog.busy {
        state.request_search_catalog(backend);
    }
}

fn render_asset_grid(ui: &mut Ui, state: &mut UiState, pal: MudroomPalette, compact: bool) {
    let mut clicked_asset: Option<String> = None;
    card_frame(pal).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("Assets ({})", state.catalog.hits.len()))
                    .strong()
                    .size(14.0),
            );
            if let Some(us) = state.catalog.search_elapsed_us {
                ui.label(RichText::new(format!("{us} us")).small().color(pal.muted));
            }
            if let Some(b) = &state.catalog.backend_label {
                ui.label(RichText::new(b).small().color(pal.muted));
            }
        });
        ui.add_space(4.0);

        if state.catalog.hits.is_empty() {
            ui.label(
                RichText::new("No matching catalog assets.")
                    .small()
                    .color(pal.muted),
            );
            return;
        }

        let scroll_max_h = if compact { 460.0 } else { 420.0 };
        let grid_w = (ui.available_width() - 4.0).max(40.0);
        const ASSET_CAP: usize = 200;
        let shown_len = state.catalog.hits.len().min(ASSET_CAP);
        let total_hits = state
            .catalog
            .total_hits
            .unwrap_or(state.catalog.hits.len())
            .max(state.catalog.hits.len());
        let row_h = if compact { 84.0 } else { 64.0 };
        egui::ScrollArea::vertical()
            .id_salt("catalog_asset_grid_scroll")
            .max_width(grid_w)
            .max_height(scroll_max_h)
            .auto_shrink([false, true])
            .show_rows(ui, row_h, shown_len, |ui, row_range| {
                for idx in row_range {
                    let row = &state.catalog.hits[idx];
                    let selected =
                        state.catalog.selected_asset_id.as_deref() == Some(row.asset_id.as_str());
                    let slot_h = (row_h - 4.0).max(40.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), slot_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            if render_asset_row_card(ui, row, selected, pal, compact) {
                                clicked_asset = Some(row.asset_id.clone());
                            }
                        },
                    );
                    ui.add_space(4.0);
                }
            });
        if total_hits > shown_len {
            ui.add_space(2.0);
            let total_label = if total_hits == 10_000 && state.catalog.facets.total_assets > 10_000
            {
                "10000+".to_owned()
            } else {
                total_hits.to_string()
            };
            ui.label(
                RichText::new(format!("Showing {shown_len} of {total_label} assets"))
                    .small()
                    .color(pal.muted),
            );
        }
    });

    if let Some(id) = clicked_asset {
        state.catalog.selected_asset_id = Some(id);
        if compact {
            state.catalog_mobile_tab = CatalogMobileTab::Inspect;
        }
    }
}

fn render_asset_row_card(
    ui: &mut Ui,
    row: &CatalogAssetRow,
    selected: bool,
    pal: MudroomPalette,
    compact: bool,
) -> bool {
    let fill = if selected {
        pal.accent.linear_multiply(0.16)
    } else {
        pal.soft
    };
    let stroke = if selected {
        Stroke::new(1.5, pal.accent)
    } else {
        Stroke::new(1.0, pal.border)
    };

    let resp = egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(&row.short_id)
                        .monospace()
                        .small()
                        .color(pal.accent),
                );
                ui.label(RichText::new(&row.primary_filename).strong());
                ui.label(
                    RichText::new(format_rating(row.rating))
                        .small()
                        .color(if row.rating < 0 { pal.err } else { pal.warn }),
                );
                if row.flag != "none" {
                    let fc = if row.flag == "pick" { pal.ok } else { pal.err };
                    ui.label(
                        RichText::new(row.flag.to_ascii_uppercase())
                            .small()
                            .strong()
                            .color(fc),
                    );
                }
                if let Some(color_lbl) = &row.color_label {
                    ui.label(
                        RichText::new(format!("[{color_lbl}]"))
                            .small()
                            .strong()
                            .color(pal.color_label_swatch(color_lbl)),
                    );
                }
            });

            ui.horizontal_wrapped(|ui| {
                let online = row.reachable_location_count();
                let offline = row.offline_location_count();
                let loc_color = if offline > 0 && online == 0 {
                    pal.err
                } else if offline > 0 {
                    pal.warn
                } else {
                    pal.ok
                };
                ui.label(
                    RichText::new(format!("Loc: {online} online / {offline} offline"))
                        .small()
                        .color(loc_color),
                );
                ui.label(
                    RichText::new(format!("Var: {}", row.variants.len()))
                        .small()
                        .color(pal.muted),
                );
                if !row.tags.is_empty() {
                    let preview: Vec<&str> = row.tags.iter().take(2).map(String::as_str).collect();
                    let extra = row.tags.len().saturating_sub(2);
                    let tag_str = if extra > 0 {
                        format!("Tags: {} (+{extra})", preview.join(", "))
                    } else {
                        format!("Tags: {}", preview.join(", "))
                    };
                    ui.label(RichText::new(tag_str).small().color(pal.muted));
                }
            });
            if compact && let Some(title) = &row.title {
                ui.label(RichText::new(title).small().color(pal.muted));
            }
        });

    resp.response.interact(egui::Sense::click()).clicked()
}

fn render_asset_inspector(ui: &mut Ui, state: &UiState, pal: MudroomPalette) {
    card_frame(pal).show(ui, |ui| {
        ui.label(RichText::new("Asset Inspector").strong().size(14.0));
        ui.add_space(4.0);

        let Some(asset) = state.catalog.selected_asset() else {
            ui.label(
                RichText::new("Select an asset row to inspect its blake3 digest, locations, tags, and variants.")
                    .small()
                    .color(pal.muted),
            );
            return;
        };

        ui.label(RichText::new(&asset.primary_filename).strong().size(14.0));
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("blake3:").small().color(pal.muted));
            ui.add(
                egui::Label::new(
                    RichText::new(&asset.asset_id)
                        .monospace()
                        .small()
                        .color(pal.accent),
                )
                .wrap(),
            );
        });
        if let Some(title) = &asset.title {
            ui.label(RichText::new(format!("Title: {title}")).small());
        }
        if let Some(desc) = &asset.description {
            ui.label(RichText::new(desc).small().color(pal.muted));
        }

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("Rating: {}", format_rating(asset.rating))).small());
            ui.label(RichText::new(format!("Flag: {}", asset.flag)).small());
            if let Some(c) = &asset.color_label {
                ui.label(
                    RichText::new(format!("Color: {c}"))
                        .small()
                        .color(pal.color_label_swatch(c)),
                );
            }
        });

        let camera = [
            asset.camera_make.as_deref(),
            asset.camera_model.as_deref(),
            asset.lens.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        if !camera.is_empty() {
            ui.label(RichText::new(camera).small().color(pal.muted));
        }
        if let Some(ct) = &asset.capture_time {
            ui.label(RichText::new(format!("Captured: {ct}")).small().color(pal.muted));
        }

        ui.add_space(6.0);
        ui.label(
            RichText::new(format!("Locations ({})", asset.locations.len()))
                .strong()
                .small(),
        );
        for loc in &asset.locations {
            let (badge, c) = if loc.present {
                ("Reachable", pal.ok)
            } else {
                ("Offline", pal.warn)
            };
            egui::Frame::NONE
                .fill(pal.soft)
                .stroke(Stroke::new(1.0, pal.border))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(6.0)
                .show(ui, |ui| {
                    ui.label(RichText::new(badge).small().strong().color(c));
                    ui.add(
                        egui::Label::new(
                            RichText::new(&loc.raw).monospace().small().color(pal.muted),
                        )
                        .wrap(),
                    );
                });
        }

        ui.add_space(6.0);
        ui.label(
            RichText::new(format!("Variants ({})", asset.variants.len()))
                .strong()
                .small(),
        );
        for v in &asset.variants {
            let title = v.name.as_deref().unwrap_or(&v.variant_id);
            let master_tag = if v.is_master { " [Master]" } else { "" };
            let edit = v.edit_summary.as_deref().unwrap_or("unmodified");
            ui.label(
                RichText::new(format!("• {title}{master_tag} — {edit}"))
                    .small()
                    .color(pal.muted),
            );
        }

        if !asset.tags.is_empty() {
            ui.add_space(6.0);
            ui.label(RichText::new("Tags").strong().small());
            ui.label(
                RichText::new(asset.tags.join(", "))
                    .small()
                    .color(pal.muted),
            );
        }
        if !asset.collections.is_empty() {
            ui.add_space(4.0);
            ui.label(RichText::new("Collections").strong().small());
            ui.label(
                RichText::new(asset.collections.join(", "))
                    .small()
                    .color(pal.muted),
            );
        }
    });
}

fn render_converter_drawer(
    ui: &mut Ui,
    state: &mut UiState,
    backend: &mut dyn TransportUiBackend,
    pal: MudroomPalette,
) {
    let compact = state.layout_mode.is_compact();
    let min_h = state.layout_mode.button_min_height();
    let input_h = if compact { min_h } else { 30.0 };

    card_frame(pal).show(ui, |ui| {
        ui.label(
            RichText::new("Star-Topology Catalog Converter (8 Formats via Mudroom Canonical)")
                .strong()
                .size(14.0),
        );
        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            let path_w = if compact {
                ui.available_width().max(60.0)
            } else {
                ui.available_width().clamp(160.0, 320.0)
            };
            ui.add_sized(
                [path_w, input_h],
                egui::TextEdit::singleline(&mut state.catalog.convert_src)
                    .desired_width(path_w)
                    .hint_text(
                        "Source path (.lrcat, .cocatalogdb, .mudroom.cat.json, .xmp dir...)",
                    ),
            );
            ui.add_sized(
                [path_w, input_h],
                egui::TextEdit::singleline(&mut state.catalog.convert_dst)
                    .desired_width(path_w)
                    .hint_text("Destination path (optional when Dry Run is checked)"),
            );
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let from_txt = state
                .catalog
                .from_fmt
                .map_or("From: Auto (infer)", CatalogFormatUi::display_label);
            egui::ComboBox::from_id_salt("convert_from_fmt")
                .selected_text(from_txt)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut state.catalog.from_fmt, None, "Auto (infer)");
                    for fmt in CatalogFormatUi::ALL {
                        ui.selectable_value(
                            &mut state.catalog.from_fmt,
                            Some(fmt),
                            fmt.display_label(),
                        );
                    }
                });

            let to_txt = state
                .catalog
                .to_fmt
                .map_or("To: Auto (infer)", CatalogFormatUi::display_label);
            egui::ComboBox::from_id_salt("convert_to_fmt")
                .selected_text(to_txt)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut state.catalog.to_fmt, None, "Auto (infer)");
                    for fmt in CatalogFormatUi::ALL {
                        ui.selectable_value(
                            &mut state.catalog.to_fmt,
                            Some(fmt),
                            fmt.display_label(),
                        );
                    }
                });

            ui.checkbox(&mut state.catalog.dry_run, "Dry Run");
            ui.checkbox(&mut state.catalog.ignore_locks, "Ignore Locks");
            ui.checkbox(
                &mut state.catalog.allow_db_copy_write,
                "Allow DB Copy Write",
            );

            if ui
                .add_enabled(
                    !state.catalog.busy,
                    egui::Button::new(RichText::new("Convert").strong())
                        .fill(pal.accent.linear_multiply(0.24))
                        .min_size(egui::vec2(100.0, min_h)),
                )
                .clicked()
            {
                state.request_convert_catalog(backend);
            }
        });

        if let Some(rep) = &state.catalog.last_report {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} -> {} (dry_run={}) · {} processed · {} created · {} sidecars",
                        rep.source_format,
                        rep.target_format,
                        rep.dry_run,
                        rep.assets_processed,
                        rep.assets_created,
                        rep.sidecars_written
                    ))
                    .small()
                    .strong(),
                );
                fidelity_badge(ui, pal, CatalogFidelityTier::Lossless, rep.lossless_count);
                fidelity_badge(
                    ui,
                    pal,
                    CatalogFidelityTier::Approximate,
                    rep.approximate_count,
                );
                fidelity_badge(
                    ui,
                    pal,
                    CatalogFidelityTier::Passthrough,
                    rep.passthrough_count,
                );
            });

            if !rep.judgment_calls.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new("Judgment Calls").strong().small());
                for jc in &rep.judgment_calls {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("[{}]", jc.fidelity.label()))
                                .small()
                                .strong()
                                .color(pal.fidelity_color(jc.fidelity)),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} ({}) — {}",
                                jc.topic, jc.policy_choice, jc.note
                            ))
                            .small()
                            .color(pal.muted),
                        );
                    });
                }
            }

            if !rep.diagnostics.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Diagnostics ({})", rep.diagnostics.len()))
                        .strong()
                        .small(),
                );
                let diag_w = (ui.available_width() - 4.0).max(40.0);
                const DIAG_CAP: usize = 100;
                let shown_diags = rep.diagnostics.len().min(DIAG_CAP);
                let total_diags =
                    (rep.lossless_count + rep.approximate_count + rep.passthrough_count)
                        .max(rep.diagnostics.len());
                let diag_row_h = 20.0;
                egui::ScrollArea::vertical()
                    .id_salt("converter_diagnostics_scroll")
                    .max_width(diag_w)
                    .max_height(180.0)
                    .auto_shrink([true, true])
                    .show_rows(ui, diag_row_h, shown_diags, |ui, row_range| {
                        for idx in row_range {
                            let d = &rep.diagnostics[idx];
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("[{}]", d.tier.label()))
                                        .small()
                                        .strong()
                                        .color(pal.fidelity_color(d.tier)),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{} {} — {}",
                                            d.direction, d.field, d.message
                                        ))
                                        .small()
                                        .color(pal.muted),
                                    )
                                    .truncate(),
                                );
                            });
                        }
                    });
                if total_diags > shown_diags {
                    ui.label(
                        RichText::new(format!(
                            "Showing {shown_diags} of {total_diags} diagnostics"
                        ))
                        .small()
                        .color(pal.muted),
                    );
                }
            }

            for c in &rep.conflicts {
                ui.label(
                    RichText::new(format!("Conflict: {c}"))
                        .small()
                        .color(pal.err),
                );
            }
            for w in &rep.warnings {
                ui.label(
                    RichText::new(format!("Warning: {w}"))
                        .small()
                        .color(pal.warn),
                );
            }
        }
    });
}

fn fidelity_badge(ui: &mut Ui, pal: MudroomPalette, tier: CatalogFidelityTier, count: usize) {
    let color = pal.fidelity_color(tier);
    ui.label(
        RichText::new(format!("{}: {count}", tier.label()))
            .small()
            .strong()
            .color(color),
    );
}

fn format_rating(rating: i8) -> String {
    match rating {
        r if r < 0 => "Rejected".to_owned(),
        0 => "0★".to_owned(),
        r => "★".repeat(usize::try_from(r).unwrap_or(0)),
    }
}
