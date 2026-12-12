use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{gio, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use broadcast_core::backend::{PipeWireBackend, RealBackend};
use broadcast_core::state::{AppRoute, Backend, BroadcastState, StateLock};
use broadcast_core::{control, filter, is_maxine_available, routing, AudioDevice, FilterHealth};

use crate::app_row::AppRow;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct BroadcastWindow {
        pub master_switch: RefCell<Option<gtk::Switch>>,
        pub app_list: RefCell<Option<gtk::ListBox>>,
        pub state: RefCell<BroadcastState>,
        pub menu_mode: Cell<bool>,
        pub toast_overlay: RefCell<Option<adw::ToastOverlay>>,
        pub health_status_label: RefCell<Option<gtk::Label>>,
        pub health_row: RefCell<Option<adw::ActionRow>>,
        /// Set while the master switch is being put back programmatically,
        /// so its handler doesn't treat that as a user toggle.
        pub syncing_switch: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for BroadcastWindow {
        const NAME: &'static str = "BroadcastWindow";
        type Type = super::BroadcastWindow;
        type ParentType = adw::ApplicationWindow;
    }

    impl ObjectImpl for BroadcastWindow {}
    impl WidgetImpl for BroadcastWindow {}
    impl WindowImpl for BroadcastWindow {}
    impl ApplicationWindowImpl for BroadcastWindow {}
    impl AdwApplicationWindowImpl for BroadcastWindow {}
}

glib::wrapper! {
    pub struct BroadcastWindow(ObjectSubclass<imp::BroadcastWindow>)
        @extends adw::ApplicationWindow, gtk::ApplicationWindow, gtk::Window, gtk::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
                    gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl BroadcastWindow {
    /// Create a new window. Pass `Some((margin_top, margin_right))` for popup
    /// mode anchored to the top-right of the screen, or `None` for a regular window.
    pub fn new(app: &adw::Application, popup: Option<(i32, i32)>) -> Self {
        let menu_mode = popup.is_some();
        let (width, height) = if menu_mode { (420, 480) } else { (560, 520) };
        let win: Self = glib::Object::builder()
            .property("application", app)
            .property("title", "Broadcast")
            .property("default-width", width)
            .property("default-height", height)
            .build();

        win.imp().menu_mode.set(menu_mode);

        if let Some((margin_top, margin_right)) = popup {
            if gtk4_layer_shell::is_supported() {
                win.init_layer_shell();
                win.set_layer(Layer::Overlay);
                win.set_namespace(Some("broadcast-popup"));
                win.set_anchor(Edge::Top, true);
                win.set_anchor(Edge::Right, true);
                win.set_margin(Edge::Top, margin_top);
                win.set_margin(Edge::Right, margin_right);
                win.set_keyboard_mode(KeyboardMode::OnDemand);
            } else {
                win.set_decorated(false);
            }
            win.set_resizable(false);

            // Close the popup when it loses focus, but only after it has been
            // active at least once.  Without the guard the window can flash and
            // disappear immediately on wlroots compositors (Hyprland, niri, …)
            // because is_active toggles during the initial presentation before
            // focus has transferred from the bar surface.
            //
            // We also defer the close by 250 ms and re-check, because opening a
            // ComboRow dropdown popover on a layer-shell surface can cause a
            // transient focus loss that should not dismiss the window.
            let was_active = Rc::new(Cell::new(false));
            win.connect_is_active_notify(move |w| {
                if w.is_active() {
                    was_active.set(true);
                } else if was_active.get() {
                    let w = w.clone();
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(250),
                        move || {
                            if !w.is_active() {
                                w.close();
                            }
                        },
                    );
                }
            });
        }

        win.setup_ui();
        win.refresh_apps();

        // Poll for stream changes every 3 seconds
        let win_weak = win.downgrade();
        glib::timeout_add_seconds_local(3, move || {
            if let Some(win) = win_weak.upgrade() {
                win.refresh_apps();
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });

        win
    }

    fn setup_ui(&self) {
        let state = BroadcastState::load().unwrap_or_default();
        let menu_mode = self.imp().menu_mode.get();

        // Global CSS: combo dropdown width + popup-mode styling
        let css = gtk::CssProvider::new();
        css.load_from_data(
            "popover > contents > scrolledwindow { min-width: 500px; }
             window.popup-mode.background {
                 background-color: rgba(230, 238, 255, 0.94);
                 border-radius: 14px;
             }",
        );
        gtk::style_context_add_provider_for_display(
            &gtk::prelude::WidgetExt::display(self),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        // Header bar (omitted in menu/popup mode)
        let header = if menu_mode {
            self.add_css_class("popup-mode");
            None
        } else {
            Some(adw::HeaderBar::new())
        };

        // Master switch in header (or inline in mic row for popup mode)
        let master_switch = gtk::Switch::new();
        master_switch.set_active(state.active);
        master_switch.set_valign(gtk::Align::Center);
        master_switch.set_tooltip_text(Some("Master toggle — enable/disable all filtering"));
        if let Some(h) = &header {
            h.pack_end(&master_switch);
        }

        // Main content
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_margin_top(12);
        content.set_margin_bottom(12);
        content.set_margin_start(12);
        content.set_margin_end(12);

        // In popup mode, add a prominent master toggle at the top
        let master_row_opt = if menu_mode {
            let master_group = adw::PreferencesGroup::new();
            master_group.set_margin_bottom(18);
            let master_row = adw::ActionRow::builder()
                .title("Broadcast")
                .subtitle(if state.active { "Active" } else { "Off" })
                .build();
            let master_icon = gtk::Image::from_icon_name("audio-volume-high-symbolic");
            master_row.add_prefix(&master_icon);
            master_row.add_suffix(&master_switch);
            master_row.set_activatable_widget(Some(&master_switch));
            master_group.add(&master_row);
            content.append(&master_group);
            Some(master_row)
        } else {
            None
        };

        // Status section
        let status_group = adw::PreferencesGroup::builder()
            .title("Filter Status")
            .description("Noise suppression for mic input and app output")
            .build();
        status_group.set_margin_bottom(18);

        let mic_row = adw::ActionRow::builder()
            .title("Clean Mic")
            .subtitle("Microphone noise suppression")
            .build();
        let mic_icon = gtk::Image::from_icon_name("audio-input-microphone-symbolic");
        mic_row.add_prefix(&mic_icon);

        let mic_status = gtk::Label::new(Some(if state.active { "Active" } else { "Bypassed" }));
        mic_status.add_css_class(if state.active { "success" } else { "dim-label" });
        mic_row.add_suffix(&mic_status);

        let output_row = adw::ActionRow::builder()
            .title("App Output")
            .subtitle("Per-app output filtering")
            .build();
        let output_icon = gtk::Image::from_icon_name("audio-speakers-symbolic");
        output_row.add_prefix(&output_icon);

        let output_status =
            gtk::Label::new(Some(if state.active { "Filtered" } else { "Bypassed" }));
        output_status.add_css_class(if state.active { "success" } else { "dim-label" });
        output_row.add_suffix(&output_status);

        status_group.add(&mic_row);
        status_group.add(&output_row);

        // Health status row
        let health_row = adw::ActionRow::builder()
            .title("Filter Health")
            .subtitle("Checking...")
            .build();
        let health_icon = gtk::Image::from_icon_name("emblem-system-symbolic");
        health_row.add_prefix(&health_icon);
        let health_status_label = gtk::Label::new(Some("…"));
        health_status_label.add_css_class("dim-label");
        let fix_btn = gtk::Button::builder()
            .label("Fix")
            .valign(gtk::Align::Center)
            .tooltip_text("Attempt to repair routing issues")
            .css_classes(vec!["flat".to_string()])
            .build();
        health_row.add_suffix(&health_status_label);
        health_row.add_suffix(&fix_btn);
        status_group.add(&health_row);

        content.append(&status_group);

        // Device selection section
        let device_group = adw::PreferencesGroup::builder()
            .title("Audio Devices")
            .description("Select which hardware devices to use")
            .build();
        device_group.set_margin_bottom(18);

        let backend = RealBackend;

        // Output device combo
        let output_devices =
            broadcast_core::list_output_devices(&backend, &state.nodes.output_sink)
                .unwrap_or_default();
        let output_combo = Self::build_device_combo(
            "Output Device",
            "Speakers / headphones for direct playback",
            &output_devices,
            state.preferred_output_sink.as_deref(),
        );
        device_group.add(&output_combo);

        // Input device combo
        let input_devices = broadcast_core::list_input_devices(&backend).unwrap_or_default();
        let input_combo = Self::build_device_combo(
            "Input Device",
            "Microphone fed into the active noise suppression backend",
            &input_devices,
            state.preferred_input_source.as_deref(),
        );
        device_group.add(&input_combo);

        // Backend selector with availability status
        let maxine_available = is_maxine_available();
        let maxine_label = if maxine_available {
            "Maxine (NVIDIA RTX)  ✓"
        } else {
            "Maxine (NVIDIA RTX)  — not installed"
        };
        let backend_model = gtk::StringList::new(&["DeepFilter (CPU)", maxine_label]);
        let backend_selected: u32 = match state.backend {
            Backend::DeepFilter => 0,
            Backend::Maxine => 1,
        };
        let backend_combo = adw::ComboRow::builder()
            .title("Backend")
            .subtitle(if maxine_available {
                "Noise suppression engine"
            } else {
                "Maxine not installed — run: scripts/install-maxine-sdk.sh"
            })
            .model(&backend_model)
            .selected(backend_selected)
            .build();
        device_group.add(&backend_combo);

        // Warn if Maxine is selected but not installed
        if state.backend == Backend::Maxine && !maxine_available {
            let warn_row = adw::ActionRow::builder()
                .title("Maxine plugin not installed")
                .subtitle("Run: NGC_API_KEY=your_key bash scripts/install-maxine-sdk.sh")
                .build();
            let warn_icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
            warn_icon.add_css_class("warning");
            warn_row.add_prefix(&warn_icon);
            device_group.add(&warn_row);
        }

        // Maxine intensity slider — only visible when Maxine backend is active
        let intensity_pct = (state.maxine_intensity * 100.0).round() as i32;
        let intensity_adj = gtk::Adjustment::new(
            intensity_pct as f64, // value
            0.0,                  // lower
            100.0,                // upper
            1.0,                  // step
            10.0,                 // page
            0.0,                  // page_size
        );
        let intensity_scale = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&intensity_adj));
        intensity_scale.set_draw_value(true);
        intensity_scale.set_value_pos(gtk::PositionType::Right);
        intensity_scale.set_digits(0);
        intensity_scale.set_hexpand(true);
        intensity_scale.set_size_request(180, -1);
        // Mark key positions
        intensity_scale.add_mark(0.0, gtk::PositionType::Bottom, Some("Off"));
        intensity_scale.add_mark(50.0, gtk::PositionType::Bottom, Some("50%"));
        intensity_scale.add_mark(100.0, gtk::PositionType::Bottom, Some("Full"));

        let intensity_row = adw::ActionRow::builder()
            .title("Suppression intensity")
            .subtitle("How aggressively Maxine removes noise (0 = off, 100 = maximum)")
            .build();
        intensity_row.add_suffix(&intensity_scale);
        intensity_row.set_visible(state.backend == Backend::Maxine);
        device_group.add(&intensity_row);

        // Dereverb costs over 1 GB of extra VRAM on some GPUs (RTX 5080),
        // so it can go.
        let dereverb_row = adw::SwitchRow::builder()
            .title("Remove room echo")
            .subtitle("Dereverb as well as denoise. On some GPUs this uses much more memory.")
            .active(state.maxine_dereverb)
            .build();
        dereverb_row.set_visible(state.backend == Backend::Maxine);
        device_group.add(&dereverb_row);

        content.append(&device_group);

        // App list section
        let app_group = adw::PreferencesGroup::builder()
            .title("Application Output")
            .description("Choose which apps get noise filtering")
            .build();

        let app_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(vec!["boxed-list".to_string()])
            .build();

        app_group.add(&app_list);
        app_group.set_margin_bottom(18);
        content.append(&app_group);

        // Default route section
        let default_group = adw::PreferencesGroup::builder().title("Defaults").build();

        let default_row = adw::ActionRow::builder()
            .title("New apps default to")
            .subtitle("Applied when a new audio stream appears")
            .build();

        let default_switch = gtk::Switch::new();
        default_switch.set_active(state.default_route == AppRoute::Filtered);
        default_switch.set_valign(gtk::Align::Center);
        default_switch.set_tooltip_text(Some("On = filtered, Off = direct"));
        default_row.add_suffix(&default_switch);
        default_row.set_activatable_widget(Some(&default_switch));

        let default_label = gtk::Label::new(Some(if state.default_route == AppRoute::Filtered {
            "Filtered"
        } else {
            "Direct"
        }));
        default_label.add_css_class("dim-label");
        default_row.add_suffix(&default_label);

        default_group.add(&default_row);
        content.append(&default_group);

        // Scrolled container
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .child(&content)
            .vexpand(true)
            .build();

        let toolbar_view = adw::ToolbarView::new();
        if let Some(h) = &header {
            toolbar_view.add_top_bar(h);
        }
        toolbar_view.set_content(Some(&scrolled));

        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_child(Some(&toolbar_view));
        self.set_content(Some(&toast_overlay));

        // Store refs
        let imp = self.imp();
        *imp.master_switch.borrow_mut() = Some(master_switch.clone());
        *imp.app_list.borrow_mut() = Some(app_list);
        *imp.state.borrow_mut() = state;
        *imp.toast_overlay.borrow_mut() = Some(toast_overlay);
        *imp.health_status_label.borrow_mut() = Some(health_status_label.clone());
        *imp.health_row.borrow_mut() = Some(health_row.clone());

        // Connect master switch. Turning Maxine on or off restarts PipeWire
        // (seconds), so the work runs on a worker thread and the switch is
        // insensitive until it finishes.
        let win = self.clone();
        master_switch.connect_state_set(move |switch, active| {
            if win.imp().syncing_switch.get() {
                return glib::Propagation::Proceed;
            }
            switch.set_sensitive(false);
            let mic_status = mic_status.clone();
            let output_status = output_status.clone();
            let master_row_opt = master_row_opt.clone();
            let switch = switch.clone();
            win.run_locked(
                move |state| control::set_active(&RealBackend, state, active),
                move |win, result| {
                    switch.set_sensitive(true);
                    let warnings = match result {
                        Ok(w) => w,
                        Err(e) => {
                            win.show_toast(&format!("Filter error: {e}"));
                            // Put the switch back without re-running this handler.
                            win.imp().syncing_switch.set(true);
                            switch.set_active(!active);
                            win.imp().syncing_switch.set(false);
                            return;
                        }
                    };
                    for w in warnings {
                        win.show_toast(&w);
                    }
                    mic_status.set_text(if active { "Active" } else { "Bypassed" });
                    output_status.set_text(if active { "Filtered" } else { "Bypassed" });
                    for label in [&mic_status, &output_status] {
                        if active {
                            label.remove_css_class("dim-label");
                            label.add_css_class("success");
                        } else {
                            label.remove_css_class("success");
                            label.add_css_class("dim-label");
                        }
                    }
                    if let Some(row) = &master_row_opt {
                        row.set_subtitle(if active { "Active" } else { "Off" });
                    }
                    win.refresh_health();
                },
            );
            glib::Propagation::Proceed
        });

        // Connect default route switch
        let win = self.clone();
        default_switch.connect_state_set(move |_switch, active| {
            let route = if active {
                AppRoute::Filtered
            } else {
                AppRoute::Direct
            };
            default_label.set_text(if active { "Filtered" } else { "Direct" });
            win.run_locked(
                move |state| {
                    state.default_route = route;
                    Ok(())
                },
                |win, result| win.toast_if_err(result, "Save error"),
            );
            glib::Propagation::Proceed
        });

        // Connect output device combo
        let win = self.clone();
        output_combo.connect_selected_notify(move |combo| {
            let idx = combo.selected() as usize;
            let sink = idx
                .checked_sub(1)
                .and_then(|i| output_devices.get(i))
                .map(|d| d.name.clone());
            win.run_locked(
                move |state| {
                    state.set_preferred_output_sink(sink);
                    if state.active {
                        routing::apply_routes(&RealBackend, state)?;
                    }
                    Ok(())
                },
                |win, result| win.toast_if_err(result, "Routing error"),
            );
        });

        // Connect input device combo
        let win = self.clone();
        input_combo.connect_selected_notify(move |combo| {
            let idx = combo.selected() as usize;
            let source = idx
                .checked_sub(1)
                .and_then(|i| input_devices.get(i))
                .map(|d| d.name.clone());
            win.run_locked(
                move |state| {
                    state.set_preferred_input_source(source);
                    Ok(())
                },
                |win, result| win.toast_if_err(result, "Save error"),
            );
        });

        // Connect backend combo. Leaving Maxine unloads it now (restarting
        // PipeWire), so the model doesn't hold VRAM until install-config.
        let win = self.clone();
        let intensity_row_clone = intensity_row.clone();
        let dereverb_row_clone = dereverb_row.clone();
        backend_combo.connect_selected_notify(move |combo| {
            let new_backend = match combo.selected() {
                1 => Backend::Maxine,
                _ => Backend::DeepFilter,
            };
            // Check Maxine availability before switching
            if new_backend == Backend::Maxine && !is_maxine_available() {
                win.show_toast(
                    "Maxine not installed. Run: NGC_API_KEY=… bash scripts/install-maxine-sdk.sh",
                );
                return;
            }
            combo.set_sensitive(false);
            intensity_row_clone.set_visible(new_backend == Backend::Maxine);
            dereverb_row_clone.set_visible(new_backend == Backend::Maxine);
            let combo = combo.clone();
            win.run_locked(
                move |state| control::switch_backend(&RealBackend, state, new_backend),
                move |win, result| {
                    combo.set_sensitive(true);
                    match result {
                        Ok(()) => win.show_toast(&format!(
                            "Backend → {new_backend}  Run: broadcast-ctl install-config --apply"
                        )),
                        Err(e) => win.show_toast(&format!("Filter error: {e}")),
                    }
                    win.refresh_health();
                },
            );
        });

        // Connect intensity slider. Applied live through the chains'
        // Intensity control, debounced so a drag sends one update.
        let win = self.clone();
        let pending: Rc<Cell<Option<glib::SourceId>>> = Rc::default();
        intensity_adj.connect_value_changed(move |adj| {
            let intensity = (adj.value() / 100.0) as f32;
            if let Some(id) = pending.take() {
                id.remove();
            }
            let win = win.clone();
            let pending_inner = pending.clone();
            let id =
                glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
                    pending_inner.set(None);
                    win.run_locked(
                        move |state| {
                            state.maxine_intensity = intensity.clamp(0.0, 1.0);
                            if state.active && state.backend == Backend::Maxine {
                                filter::apply_maxine_intensity(&RealBackend, state)?;
                            }
                            Ok(())
                        },
                        |win, result| win.toast_if_err(result, "Intensity error"),
                    );
                });
            pending.set(Some(id));
        });

        // Connect dereverb switch. While Maxine runs this restarts PipeWire
        // (the effect is chosen at load), so it runs off the main thread.
        let win = self.clone();
        dereverb_row.connect_active_notify(move |row| {
            let enabled = row.is_active();
            row.set_sensitive(false);
            let row = row.clone();
            win.run_locked(
                move |state| control::set_dereverb(&RealBackend, state, enabled),
                move |win, result| {
                    row.set_sensitive(true);
                    match result {
                        Ok(warnings) => {
                            for w in warnings {
                                win.show_toast(&w);
                            }
                        }
                        Err(e) => win.show_toast(&format!("Dereverb error: {e}")),
                    }
                    win.refresh_health();
                },
            );
        });

        // Connect Fix button
        let win = self.clone();
        fix_btn.connect_clicked(move |_| {
            let backend = RealBackend;
            let state = win.imp().state.borrow();
            let health = filter::filter_health(&backend, &state);
            drop(state);
            if health.is_ok() {
                win.show_toast("✓ Routing looks healthy");
                return;
            }
            let state = win.imp().state.borrow();
            let source = state.filtered_source_name();
            if !health.default_source_correct {
                if let Err(e) = backend.set_default_source(source) {
                    win.show_toast(&format!("Could not set default source: {e}"));
                }
            }
            if state.active {
                if let Err(e) = routing::apply_routes(&backend, &state) {
                    drop(state);
                    win.show_toast(&format!("Routing repair failed: {e}"));
                    return;
                }
            }
            drop(state);
            win.show_toast("✓ Routing repaired");
            win.refresh_health();
        });
    }

    fn build_device_combo(
        title: &str,
        subtitle: &str,
        devices: &[AudioDevice],
        current_pref: Option<&str>,
    ) -> adw::ComboRow {
        let model = gtk::StringList::new(&[]);
        model.append("(Auto-detect)");
        for dev in devices {
            model.append(&dev.description);
        }

        let selected: u32 = match current_pref {
            Some(pref) => devices
                .iter()
                .position(|d| d.name == pref)
                .map(|i| (i + 1) as u32)
                .unwrap_or(0),
            None => 0,
        };

        adw::ComboRow::builder()
            .title(title)
            .subtitle(subtitle)
            .model(&model)
            .selected(selected)
            .build()
    }

    fn refresh_apps(&self) {
        let imp = self.imp();
        let app_list = imp.app_list.borrow();
        let app_list = match app_list.as_ref() {
            Some(list) => list,
            None => return,
        };

        // Clear existing rows
        while let Some(child) = app_list.first_child() {
            app_list.remove(&child);
        }

        // Pick up changes broadcast-ctl or the Omarchy panel made since.
        if let Ok(latest) = BroadcastState::load() {
            *imp.state.borrow_mut() = latest;
        }

        let backend = RealBackend;
        let state = imp.state.borrow();

        let apps = match routing::list_apps(&backend, &state) {
            Ok(apps) => apps,
            Err(_) => return,
        };

        for app in &apps {
            let name = if !app.name.is_empty() {
                &app.name
            } else {
                &app.binary
            };

            let saved_route = state.route_for(&app.binary);
            let row = AppRow::new(name, &app.binary, &app.media, saved_route);

            let win = self.clone();
            let binary = app.binary.clone();
            row.connect_route_changed(move |route| {
                let binary = binary.clone();
                win.run_locked(
                    move |state| {
                        state.set_app_route(&binary, route);
                        if state.active {
                            routing::route_app(&RealBackend, state, &binary, route)?;
                        }
                        Ok(())
                    },
                    |win, result| win.toast_if_err(result, "Route error"),
                );
            });

            app_list.append(&row.widget());
        }

        drop(state);
        self.refresh_health();
    }

    fn refresh_health(&self) {
        let imp = self.imp();
        let label_guard = imp.health_status_label.borrow();
        let row_guard = imp.health_row.borrow();
        let (label, row) = match (label_guard.as_ref(), row_guard.as_ref()) {
            (Some(l), Some(r)) => (l, r),
            _ => return,
        };

        let backend = RealBackend;
        let state = imp.state.borrow();
        let health = filter::filter_health(&backend, &state);
        drop(state);

        Self::apply_health_display(label, row, &health);
    }

    fn apply_health_display(label: &gtk::Label, row: &adw::ActionRow, health: &FilterHealth) {
        if health.is_ok() {
            label.set_text("OK");
            label.remove_css_class("warning");
            label.remove_css_class("error");
            label.add_css_class("success");
            row.set_subtitle("All filters running normally");
        } else {
            let issues_text = health.issues.join(" • ");
            let short = if health.filters_loaded {
                "⚠ Degraded"
            } else {
                "✗ Filters not loaded"
            };
            label.set_text(short);
            label.remove_css_class("success");
            label.remove_css_class("error");
            label.add_css_class("warning");
            row.set_subtitle(&issues_text);
        }
    }

    /// Run `work` on a worker thread against the latest saved state, under
    /// the cross-process state lock, then save it and hand the result to
    /// `done` back on the main thread.
    ///
    /// Always loading fresh from disk (rather than mutating this window's
    /// copy) keeps changes made meanwhile by broadcast-ctl or the Omarchy
    /// panel; working off-thread keeps the window responsive while the lock
    /// waits on another toggle, or while PipeWire restarts.
    fn run_locked<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut BroadcastState) -> anyhow::Result<T> + Send + 'static,
        done: impl FnOnce(&Self, anyhow::Result<T>) + 'static,
    ) {
        let win = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let _lock = StateLock::acquire()?;
                let mut state = BroadcastState::load()?;
                let out = work(&mut state)?;
                state.save()?;
                Ok((state, out))
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("background task panicked")));
            let result = result.map(|(state, out)| {
                *win.imp().state.borrow_mut() = state;
                out
            });
            done(&win, result);
        });
    }

    fn toast_if_err(&self, result: anyhow::Result<()>, what: &str) {
        if let Err(e) = result {
            self.show_toast(&format!("{what}: {e}"));
        }
    }

    fn show_toast(&self, msg: &str) {
        if let Some(overlay) = self.imp().toast_overlay.borrow().as_ref() {
            let toast = adw::Toast::new(msg);
            toast.set_timeout(4);
            overlay.add_toast(toast);
        }
    }
}
