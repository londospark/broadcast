use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

use crate::backend::PipeWireBackend;
use crate::pipewire;
use crate::state::{Backend, BroadcastState};

/// Health report for the broadcast filter chains.
#[derive(Debug, Clone, Serialize)]
pub struct FilterHealth {
    /// Both filter chain nodes exist in PipeWire.
    pub filters_loaded: bool,
    /// The input (mic) filter chain is in a running state (not suspended).
    pub input_running: bool,
    /// The output (speaker) filter chain is in a running state (not suspended).
    pub output_running: bool,
    /// The system default audio source is the clean (filtered) mic.
    pub default_source_correct: bool,
    /// A muted ALSA capture device is feeding the filter chain, so the clean
    /// mic passes digital silence through while reading as unmuted.
    pub input_muted: bool,
    /// Names of the muted ALSA capture devices behind `input_muted`.
    pub muted_inputs: Vec<String>,
    /// Human-readable list of detected issues.
    pub issues: Vec<String>,
}

impl FilterHealth {
    /// Returns true when everything is healthy and no issues are present.
    pub fn is_ok(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Check the health of the broadcast filter chains.
/// Verifies that the filter nodes exist, are running, and the default source is correct.
pub fn filter_health(backend: &dyn PipeWireBackend, state: &BroadcastState) -> FilterHealth {
    let mut issues = Vec::new();

    let objects = match backend.pw_dump() {
        Ok(o) => o,
        Err(e) => {
            return FilterHealth {
                filters_loaded: false,
                input_running: false,
                output_running: false,
                default_source_correct: false,
                input_muted: false,
                muted_inputs: Vec::new(),
                issues: vec![format!("Failed to query PipeWire: {e}")],
            };
        }
    };

    let input_id = pipewire::find_node_id_in(&objects, &state.nodes.input_capture);
    let output_id = pipewire::find_node_id_in(&objects, &state.nodes.output_sink);

    let filters_loaded = input_id.is_some() && output_id.is_some();
    // Maxine is unloaded while off (that's what frees its VRAM), so missing
    // nodes then are expected, not a fault. DeepFilterNet stays loaded.
    let expect_loaded = state.active || state.backend == Backend::DeepFilter;
    if !filters_loaded && expect_loaded {
        if input_id.is_none() {
            issues.push(format!(
                "Input filter node '{}' not found — check PipeWire filter chain config",
                state.nodes.input_capture
            ));
        }
        if output_id.is_none() {
            issues.push(format!(
                "Output filter node '{}' not found — check PipeWire filter chain config",
                state.nodes.output_sink
            ));
        }
    }

    // Check node states in pw-dump output
    let input_running = check_node_running(&objects, &state.nodes.input_capture);
    let output_running = check_node_running(&objects, &state.nodes.output_sink);

    if filters_loaded && !input_running {
        // The input capture node has node.passive = true — it suspends when no app
        // is actively recording from deepfilter_mic. This is expected, not an error.
        // Only flag it if broadcast is actively enabled and we expect it to be running.
        // For now we track it for information purposes but don't raise an issue.
    }
    if filters_loaded && !output_running {
        // The output filter sink suspends when no apps are currently playing through it.
        // This is expected passive behaviour — it wakes up as soon as audio is routed to it.
        // Only flag it as an error if the node is missing entirely (handled above).
    }

    // Check that the default source is the clean mic. Only while on: off
    // bypasses the filter, and "fixing" the default to a Maxine mic that is
    // unloaded would point apps at a source that doesn't exist.
    let expected_source = &state.nodes.input_capture.replace("capture.", "");
    let default_source_correct = match backend.get_default_source() {
        Ok(source) => {
            // Accept either the playback node name or an exact match
            source == *expected_source || source.contains(expected_source.as_str())
        }
        Err(_) => false,
    };
    if !default_source_correct && state.active {
        let current = backend
            .get_default_source()
            .unwrap_or_else(|_| "(unknown)".to_string());
        issues.push(format!(
            "Default source is '{current}' — should be '{expected_source}' (filtered mic). \
             Run: broadcast-ctl fix-routing"
        ));
    }

    // A muted ALSA device behind an unmuted clean mic is the silent failure
    // mode: apps record silence, and nothing in the UI shows a mute. Checked
    // whenever the filtered mic is the default, because that is when the mute
    // is invisible — a muted hardware mic that is itself the default is a
    // deliberate, visible choice.
    let muted_inputs = if default_source_correct {
        backend
            .list_sources()
            .map(|sources| pipewire::muted_alsa_sources(&sources))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    for name in &muted_inputs {
        issues.push(format!(
            "Hardware input '{name}' is muted — the filtered mic is passing through silence. \
             Run: broadcast-ctl fix-routing"
        ));
    }

    FilterHealth {
        filters_loaded,
        input_running,
        output_running,
        default_source_correct,
        input_muted: !muted_inputs.is_empty(),
        muted_inputs,
        issues,
    }
}

/// Returns true if the named node is present and not in a suspended state.
fn check_node_running(objects: &[Value], node_name: &str) -> bool {
    for obj in objects {
        if obj.get("type").and_then(|t| t.as_str()) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let props = match obj.pointer("/info/props").and_then(|p| p.as_object()) {
            Some(p) => p,
            None => continue,
        };
        let name = props
            .get("node.name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name != node_name {
            continue;
        }
        // If the node has a state field, check it's not "suspended"
        if let Some(state_str) = obj.pointer("/info/state").and_then(|v| v.as_str()) {
            return state_str != "suspended";
        }
        // Node exists but no state field — assume running
        return true;
    }
    false
}

/// Filter-chain control that DeepFilterNet's on/off is driven by: the
/// attenuation limit, where 0 dB passes audio through untouched and 100 dB
/// allows full suppression. Named `<graph node>:<LADSPA port>`, the form
/// filter-chain's Props `params` expects — see the configs install-config
/// writes.
pub const DEEPFILTER_CONTROL: &str = "deepfilter:Attenuation Limit (dB)";

/// Filter-chain control for the Maxine denoiser's wet/dry mix, 0.0–1.0.
pub const MAXINE_CONTROL: &str = "maxine_denoiser:Intensity";

/// The Props pod that sets one filter-chain control. A bare value with no
/// control name (what this used to send) is silently ignored by PipeWire.
pub fn control_param(control: &str, value: f64) -> String {
    let control = control.replace('\\', "\\\\").replace('"', "\\\"");
    // `{:?}` keeps the decimal point (1.0, not 1) so pw-cli sends a Float,
    // the type a LADSPA control port is.
    format!(r#"{{ params = [ "{control}" {value:?} ] }}"#)
}

/// Set a filter-chain control on the node named `node_name` in `objects`.
/// Returns false, without error, when no such node exists — e.g. right after
/// a PipeWire restart, or while the Maxine chains are unloaded.
pub fn set_control(
    backend: &dyn PipeWireBackend,
    objects: &[Value],
    node_name: &str,
    control: &str,
    value: f64,
) -> Result<bool> {
    let Some(id) = pipewire::find_node_id_in(objects, node_name) else {
        return Ok(false);
    };
    backend.set_param(u64::from(id), "Props", &control_param(control, value))?;
    Ok(true)
}

/// Turn filtering on or off for the configured backend.
///
/// Maxine is loaded only while broadcast is on *and* using Maxine; every
/// other combination unloads it, which restarts PipeWire so the GPU memory
/// the model holds is released (see `pipewire::set_maxine_enabled`). That
/// happens first, because a restart renumbers every node.
///
/// DeepFilterNet stays loaded either way and is switched through its
/// attenuation control on the mic chain. Its output chain has the same
/// control, but bypassing it is routing's job.
pub fn set_filter_active(
    backend: &dyn PipeWireBackend,
    state: &BroadcastState,
    active: bool,
) -> Result<()> {
    let want_maxine = active && state.backend == Backend::Maxine;
    if want_maxine {
        backend.set_maxine_enabled(true)?;
    } else if let Err(e) = backend.set_maxine_enabled(false) {
        eprintln!("⚠  Could not unload the Maxine filter chains: {e}");
    }

    let objects = backend.pw_dump()?;
    match state.backend {
        Backend::DeepFilter => {
            let limit = if active { 100.0 } else { 0.0 };
            set_control(
                backend,
                &objects,
                &state.nodes.input_capture,
                DEEPFILTER_CONTROL,
                limit,
            )?;
        }
        // Off means unloaded, so there is nothing left to set.
        Backend::Maxine if active => {
            apply_maxine_intensity_in(backend, &objects, state)?;
        }
        Backend::Maxine => {}
    }
    Ok(())
}

/// Push `state.maxine_intensity` to the running Maxine chains, so a change
/// takes effect immediately instead of on the next PipeWire restart.
/// Returns how many chains were updated (0 when they aren't loaded).
pub fn apply_maxine_intensity(
    backend: &dyn PipeWireBackend,
    state: &BroadcastState,
) -> Result<u32> {
    let objects = backend.pw_dump()?;
    apply_maxine_intensity_in(backend, &objects, state)
}

fn apply_maxine_intensity_in(
    backend: &dyn PipeWireBackend,
    objects: &[Value],
    state: &BroadcastState,
) -> Result<u32> {
    let value = f64::from(state.maxine_intensity.clamp(0.0, 1.0));
    let mut updated = 0;
    for node in [&state.nodes.input_capture, &state.nodes.output_sink] {
        if set_control(backend, objects, node, MAXINE_CONTROL, value)? {
            updated += 1;
        }
    }
    Ok(updated)
}

/// Check if the filter chain nodes exist in PipeWire.
pub fn filters_loaded(backend: &dyn PipeWireBackend, state: &BroadcastState) -> Result<bool> {
    let objects = backend.pw_dump()?;
    let input = pipewire::find_node_id_in(&objects, &state.nodes.input_capture);
    let output = pipewire::find_node_id_in(&objects, &state.nodes.output_sink);
    Ok(input.is_some() && output.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::MockBackend;
    use serde_json::json;

    fn default_state() -> BroadcastState {
        BroadcastState::default()
    }

    fn pw_dump_with_both_nodes() -> Vec<serde_json::Value> {
        vec![
            json!({
                "id": 42,
                "type": "PipeWire:Interface:Node",
                "info": { "props": { "node.name": "capture.deepfilter_mic" } }
            }),
            json!({
                "id": 43,
                "type": "PipeWire:Interface:Node",
                "info": { "props": { "node.name": "broadcast_filter_sink" } }
            }),
        ]
    }

    fn maxine_state(active: bool, intensity: f32) -> BroadcastState {
        let mut s = default_state();
        s.set_backend(Backend::Maxine);
        s.active = active;
        s.maxine_intensity = intensity;
        s
    }

    fn pw_dump_with_maxine_nodes() -> Vec<serde_json::Value> {
        vec![
            json!({
                "id": 50,
                "type": "PipeWire:Interface:Node",
                "info": { "props": { "node.name": "capture.maxine_mic" } }
            }),
            json!({
                "id": 51,
                "type": "PipeWire:Interface:Node",
                "info": { "props": { "node.name": "broadcast_maxine_sink" } }
            }),
        ]
    }

    // ── control_param ─────────────────────────────────────────────────

    #[test]
    fn test_control_param_names_the_control() {
        // The regression: the pod used to carry "Spa:Float" where the control
        // name belongs, which PipeWire ignores without an error.
        assert_eq!(
            control_param(DEEPFILTER_CONTROL, 100.0),
            r#"{ params = [ "deepfilter:Attenuation Limit (dB)" 100.0 ] }"#
        );
        assert_eq!(
            control_param(MAXINE_CONTROL, 0.5),
            r#"{ params = [ "maxine_denoiser:Intensity" 0.5 ] }"#
        );
    }

    #[test]
    fn test_control_param_escapes_quotes() {
        assert_eq!(
            control_param(r#"a"b\c"#, 1.0),
            r#"{ params = [ "a\"b\\c" 1.0 ] }"#
        );
    }

    // ── set_filter_active: DeepFilter ─────────────────────────────────

    #[test]
    fn test_set_filter_active_deepfilter_on_sets_full_attenuation_on_mic() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_both_nodes();

        set_filter_active(&backend, &default_state(), true).unwrap();

        // Only the mic chain is switched through its control; routing
        // bypasses the output chain when broadcast is off.
        assert_eq!(
            *backend.set_params.borrow(),
            vec![(42, "Props".into(), control_param(DEEPFILTER_CONTROL, 100.0))]
        );
    }

    #[test]
    fn test_set_filter_active_deepfilter_off_passes_mic_through() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_both_nodes();

        set_filter_active(&backend, &default_state(), false).unwrap();

        assert_eq!(
            *backend.set_params.borrow(),
            vec![(42, "Props".into(), control_param(DEEPFILTER_CONTROL, 0.0))]
        );
    }

    #[test]
    fn test_set_filter_active_deepfilter_unloads_maxine_either_way() {
        for active in [true, false] {
            let backend = MockBackend::new();
            *backend.pw_dump_result.borrow_mut() = pw_dump_with_both_nodes();
            set_filter_active(&backend, &default_state(), active).unwrap();
            assert_eq!(*backend.maxine_enabled_calls.borrow(), vec![false]);
        }
    }

    #[test]
    fn test_set_filter_active_tolerates_failed_maxine_unload() {
        // Turning off must still go through (and bypass routing must still
        // run in the caller) even if moving the Maxine configs failed.
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_both_nodes();
        *backend.maxine_enable_error.borrow_mut() = Some("read-only fs".into());

        set_filter_active(&backend, &default_state(), false).unwrap();
        assert_eq!(backend.set_params.borrow().len(), 1);
    }

    // ── set_filter_active: Maxine ─────────────────────────────────────

    #[test]
    fn test_set_filter_active_maxine_on_loads_and_applies_intensity() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_maxine_nodes();

        set_filter_active(&backend, &maxine_state(true, 0.25), true).unwrap();

        assert_eq!(*backend.maxine_enabled_calls.borrow(), vec![true]);
        let expected = control_param(MAXINE_CONTROL, 0.25);
        assert_eq!(
            *backend.set_params.borrow(),
            vec![
                (50, "Props".into(), expected.clone()),
                (51, "Props".into(), expected)
            ]
        );
    }

    #[test]
    fn test_set_filter_active_maxine_off_unloads_and_sets_nothing() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_maxine_nodes();

        set_filter_active(&backend, &maxine_state(false, 1.0), false).unwrap();

        assert_eq!(*backend.maxine_enabled_calls.borrow(), vec![false]);
        assert!(backend.set_params.borrow().is_empty());
    }

    #[test]
    fn test_set_filter_active_maxine_on_propagates_load_failure() {
        let backend = MockBackend::new();
        *backend.maxine_enable_error.borrow_mut() = Some("plugin not found".into());

        let err = set_filter_active(&backend, &maxine_state(true, 1.0), true).unwrap_err();
        assert!(err.to_string().contains("plugin not found"));
    }

    // ── apply_maxine_intensity ────────────────────────────────────────

    #[test]
    fn test_apply_maxine_intensity_updates_both_chains() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_maxine_nodes();

        let n = apply_maxine_intensity(&backend, &maxine_state(true, 0.6)).unwrap();
        assert_eq!(n, 2);
        assert!(backend
            .set_params
            .borrow()
            .iter()
            .all(|(_, _, v)| v.contains("maxine_denoiser:Intensity")));
    }

    #[test]
    fn test_apply_maxine_intensity_when_unloaded_is_a_no_op() {
        let backend = MockBackend::new();
        let n = apply_maxine_intensity(&backend, &maxine_state(false, 0.6)).unwrap();
        assert_eq!(n, 0);
        assert!(backend.set_params.borrow().is_empty());
    }

    #[test]
    fn test_set_control_node_not_found() {
        let backend = MockBackend::new();
        assert!(!set_control(&backend, &[], "nonexistent_node", MAXINE_CONTROL, 0.5).unwrap());
        assert!(backend.set_params.borrow().is_empty());
    }

    #[test]
    fn test_filters_loaded_both_present() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_both_nodes();
        let state = default_state();

        assert!(filters_loaded(&backend, &state).unwrap());
    }

    #[test]
    fn test_filters_loaded_missing() {
        let backend = MockBackend::new();
        // Only the input node, missing the output
        *backend.pw_dump_result.borrow_mut() = vec![json!({
            "id": 42,
            "type": "PipeWire:Interface:Node",
            "info": { "props": { "node.name": "capture.deepfilter_mic" } }
        })];
        let state = default_state();

        assert!(!filters_loaded(&backend, &state).unwrap());
    }

    // ── filter_health ─────────────────────────────────────────────────

    fn pw_dump_with_running_nodes() -> Vec<serde_json::Value> {
        vec![
            json!({
                "id": 42,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "running",
                    "props": { "node.name": "capture.deepfilter_mic" }
                }
            }),
            json!({
                "id": 43,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "running",
                    "props": { "node.name": "broadcast_filter_sink" }
                }
            }),
        ]
    }

    #[test]
    fn test_filter_health_all_ok() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_running_nodes();
        *backend.default_source_name.borrow_mut() = "deepfilter_mic".to_string();
        let state = default_state();

        let h = filter_health(&backend, &state);
        assert!(h.filters_loaded);
        assert!(h.input_running);
        assert!(h.output_running);
        assert!(h.default_source_correct);
        assert!(h.is_ok());
        assert!(h.issues.is_empty());
    }

    #[test]
    fn test_filter_health_wrong_default_source() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_running_nodes();
        *backend.default_source_name.borrow_mut() = "alsa_input.usb-Razer_something".to_string();
        let state = default_state();

        let h = filter_health(&backend, &state);
        assert!(!h.default_source_correct);
        assert!(!h.is_ok());
        assert!(h.issues.iter().any(|i| i.contains("Default source")));
    }

    #[test]
    fn test_filter_health_suspended_nodes() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = vec![
            json!({
                "id": 42,
                "type": "PipeWire:Interface:Node",
                "info": { "state": "suspended", "props": { "node.name": "capture.deepfilter_mic" } }
            }),
            json!({
                "id": 43,
                "type": "PipeWire:Interface:Node",
                "info": { "state": "suspended", "props": { "node.name": "broadcast_filter_sink" } }
            }),
        ];
        *backend.default_source_name.borrow_mut() = "deepfilter_mic".to_string();
        let state = default_state();

        let h = filter_health(&backend, &state);
        assert!(h.filters_loaded);
        assert!(!h.input_running);
        assert!(!h.output_running);
        // Both input and output suspended are fine — passive nodes that wake on demand.
        // No issues should be reported when only the filter chains are suspended.
        assert!(
            h.is_ok(),
            "suspended filters are expected passive behaviour, not an error"
        );
    }

    #[test]
    fn test_filter_health_nodes_missing() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = vec![];
        *backend.default_source_name.borrow_mut() = "deepfilter_mic".to_string();
        let state = default_state();

        let h = filter_health(&backend, &state);
        assert!(!h.filters_loaded);
        assert!(!h.is_ok());
        assert!(h.issues.len() >= 2); // one per missing node
    }

    #[test]
    fn test_filter_health_flags_muted_hardware_input() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_running_nodes();
        *backend.default_source_name.borrow_mut() = "deepfilter_mic".to_string();
        *backend.sources.borrow_mut() = vec![
            json!({ "name": "deepfilter_mic", "mute": false }),
            json!({ "name": "alsa_input.pci-0000_00_1f.3.analog-stereo", "mute": true }),
        ];
        let state = default_state();

        let h = filter_health(&backend, &state);
        assert!(h.input_muted);
        assert_eq!(
            h.muted_inputs,
            vec!["alsa_input.pci-0000_00_1f.3.analog-stereo".to_string()]
        );
        assert!(!h.is_ok());
        assert!(h.issues.iter().any(|i| i.contains("is muted")));
    }

    #[test]
    fn test_filter_health_ignores_muted_input_when_it_is_the_default() {
        let backend = MockBackend::new();
        *backend.pw_dump_result.borrow_mut() = pw_dump_with_running_nodes();
        *backend.default_source_name.borrow_mut() =
            "alsa_input.pci-0000_00_1f.3.analog-stereo".to_string();
        *backend.sources.borrow_mut() = vec![json!({
            "name": "alsa_input.pci-0000_00_1f.3.analog-stereo",
            "mute": true
        })];
        let state = default_state();

        // The default source is already wrong, so the mute is visible to the
        // user in the usual place. Report the default-source issue only.
        let h = filter_health(&backend, &state);
        assert!(!h.input_muted);
        assert!(!h.default_source_correct);
        assert_eq!(h.issues.len(), 1);
    }

    #[test]
    fn test_filter_health_maxine_off_is_healthy_with_chains_unloaded() {
        // Off unloads Maxine on purpose; the Omarchy panel must not show red
        // issues (or offer "fix-routing") for that.
        let backend = MockBackend::new();
        *backend.default_source_name.borrow_mut() = "alsa_input.hw".to_string();
        let mut state = default_state();
        state.set_backend(Backend::Maxine);
        state.active = false;

        let h = filter_health(&backend, &state);
        assert!(!h.filters_loaded);
        assert!(h.is_ok(), "unexpected issues: {:?}", h.issues);
    }

    #[test]
    fn test_filter_health_maxine_on_with_chains_missing_is_an_issue() {
        let backend = MockBackend::new();
        *backend.default_source_name.borrow_mut() = "maxine_mic".to_string();
        let mut state = default_state();
        state.set_backend(Backend::Maxine);

        let h = filter_health(&backend, &state);
        assert_eq!(h.issues.len(), 2, "{:?}", h.issues);
    }

    #[test]
    fn test_filter_health_deepfilter_off_still_expects_chains() {
        let backend = MockBackend::new();
        let mut state = default_state();
        state.active = false;

        let h = filter_health(&backend, &state);
        assert!(h.issues.iter().all(|i| i.contains("not found")));
        assert_eq!(h.issues.len(), 2);
    }
}
