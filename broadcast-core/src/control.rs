//! The user-facing actions shared by broadcast-ctl and broadcast-gui, so
//! both front ends do exactly the same thing and it is tested once.
//!
//! These change PipeWire but not the state file: callers load, call, and
//! save under a [`crate::state::StateLock`].

use anyhow::Result;

use crate::backend::PipeWireBackend;
use crate::state::{Backend, BroadcastState};
use crate::{filter, routing};

/// Turn broadcast on or off: load or unload the filters, then route
/// streams through or around them. Sets `state.active`.
///
/// A filter failure is an error and leaves `state.active` unchanged, so the
/// caller doesn't save a state PipeWire isn't in. Routing failures after
/// that are returned as warnings: the switch itself has happened, and
/// failing then would skip saving it.
pub fn set_active(
    backend: &dyn PipeWireBackend,
    state: &mut BroadcastState,
    active: bool,
) -> Result<Vec<String>> {
    let mut next = state.clone();
    next.active = active;
    filter::set_filter_active(backend, &next, active)?;
    *state = next;

    let mut warnings = Vec::new();
    if active {
        if let Err(e) = routing::apply_routes(backend, state) {
            warnings.push(format!("Routing error: {e}"));
        }
        let source = state.filtered_source_name();
        if let Err(e) = backend.set_default_source(source) {
            warnings.push(format!("Could not set default source to '{source}': {e}"));
        }
    } else if let Err(e) = routing::bypass_all(backend, state) {
        warnings.push(format!("Bypass error: {e}"));
    }
    Ok(warnings)
}

/// Switch the noise suppression backend. While broadcast is on, the
/// filters are switched over right away. While it is off, leaving Maxine
/// still unloads it immediately, so the model doesn't keep holding VRAM
/// until the next `install-config`.
pub fn switch_backend(
    backend: &dyn PipeWireBackend,
    state: &mut BroadcastState,
    new_backend: Backend,
) -> Result<()> {
    state.set_backend(new_backend);
    if state.active {
        filter::set_filter_active(backend, state, true)
    } else if new_backend != Backend::Maxine {
        backend.set_maxine_enabled(false).map(|_| ())
    } else {
        Ok(())
    }
}

/// Choose dereverb_denoiser (`true`) or the plain denoiser for Maxine.
/// The plugin picks its effect from PipeWire's environment at startup, so
/// while Maxine is loaded this restarts PipeWire and re-applies routes and
/// the default source (returned as warnings if they fail). Otherwise the
/// choice is recorded for Maxine's next load. Sets `state.maxine_dereverb`.
pub fn set_dereverb(
    backend: &dyn PipeWireBackend,
    state: &mut BroadcastState,
    dereverb: bool,
) -> Result<Vec<String>> {
    backend.set_maxine_effect(dereverb)?;
    let changed = state.maxine_dereverb != dereverb;
    state.maxine_dereverb = dereverb;
    if changed && state.active && state.backend == Backend::Maxine {
        backend.restart_pipewire()?;
        return set_active(backend, state, true);
    }
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::MockBackend;
    use serde_json::json;

    fn backend_with_hw_sink() -> MockBackend {
        let b = MockBackend::new();
        *b.sinks.borrow_mut() = vec![json!({
            "index": 5,
            "properties": { "node.name": "alsa_output.hw", "media.class": "Audio/Sink" }
        })];
        b
    }

    #[test]
    fn test_set_active_off_unloads_maxine_and_bypasses() {
        let backend = backend_with_hw_sink();
        let mut state = BroadcastState::default();
        state.set_backend(Backend::Maxine);

        let warnings = set_active(&backend, &mut state, false).unwrap();

        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!state.active);
        assert_eq!(*backend.maxine_enabled_calls.borrow(), vec![false]);
        assert!(backend.set_default_sources.borrow().is_empty());
    }

    #[test]
    fn test_set_active_on_loads_maxine_and_pins_clean_mic() {
        let backend = backend_with_hw_sink();
        let mut state = BroadcastState::default();
        state.set_backend(Backend::Maxine);
        state.active = false;

        set_active(&backend, &mut state, true).unwrap();

        assert!(state.active);
        assert_eq!(*backend.maxine_enabled_calls.borrow(), vec![true]);
        assert_eq!(*backend.set_default_sources.borrow(), vec!["maxine_mic"]);
    }

    #[test]
    fn test_set_active_filter_failure_leaves_state_untouched() {
        let backend = backend_with_hw_sink();
        *backend.maxine_enable_error.borrow_mut() = Some("plugin not found".into());
        let mut state = BroadcastState::default();
        state.set_backend(Backend::Maxine);
        state.active = false;

        assert!(set_active(&backend, &mut state, true).is_err());
        assert!(
            !state.active,
            "must not record ON when the filters didn't load"
        );
    }

    #[test]
    fn test_set_active_routing_failure_is_a_warning_not_an_error() {
        // No hardware sink at all: routing can't work, but the switch
        // already happened and must still be saved by the caller.
        let backend = MockBackend::new();
        let mut state = BroadcastState::default();

        let warnings = set_active(&backend, &mut state, false).unwrap();
        assert!(!state.active);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Bypass error"));
    }

    #[test]
    fn test_switch_backend_away_from_maxine_while_off_unloads_it() {
        let backend = MockBackend::new();
        let mut state = BroadcastState::default();
        state.set_backend(Backend::Maxine);
        state.active = false;

        switch_backend(&backend, &mut state, Backend::DeepFilter).unwrap();

        assert_eq!(state.backend, Backend::DeepFilter);
        assert_eq!(state.nodes.input_capture, "capture.deepfilter_mic");
        assert_eq!(*backend.maxine_enabled_calls.borrow(), vec![false]);
    }

    #[test]
    fn test_switch_backend_to_maxine_while_off_loads_nothing() {
        let backend = MockBackend::new();
        let mut state = BroadcastState {
            active: false,
            ..Default::default()
        };

        switch_backend(&backend, &mut state, Backend::Maxine).unwrap();

        assert_eq!(state.backend, Backend::Maxine);
        assert!(backend.maxine_enabled_calls.borrow().is_empty());
    }

    #[test]
    fn test_switch_backend_while_on_switches_filters_over() {
        for (to, expected) in [(Backend::Maxine, true), (Backend::DeepFilter, false)] {
            let backend = MockBackend::new();
            let mut state = BroadcastState::default();
            switch_backend(&backend, &mut state, to).unwrap();
            assert_eq!(*backend.maxine_enabled_calls.borrow(), vec![expected]);
        }
    }

    #[test]
    fn test_set_dereverb_while_maxine_runs_restarts_and_reapplies() {
        let backend = backend_with_hw_sink();
        let mut state = BroadcastState::default();
        state.set_backend(Backend::Maxine);

        let warnings = set_dereverb(&backend, &mut state, false).unwrap();

        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!state.maxine_dereverb);
        assert_eq!(*backend.maxine_effect_calls.borrow(), vec![false]);
        assert_eq!(backend.restarts.get(), 1);
        // Routes and the clean mic come back after the restart.
        assert_eq!(*backend.set_default_sources.borrow(), vec!["maxine_mic"]);
    }

    #[test]
    fn test_set_dereverb_unchanged_does_not_restart() {
        let backend = MockBackend::new();
        let mut state = BroadcastState::default();
        state.set_backend(Backend::Maxine);

        set_dereverb(&backend, &mut state, true).unwrap();

        assert_eq!(*backend.maxine_effect_calls.borrow(), vec![true]);
        assert_eq!(backend.restarts.get(), 0);
    }

    #[test]
    fn test_set_dereverb_while_off_or_on_deepfilter_waits_for_next_load() {
        let off = BroadcastState {
            active: false,
            backend: Backend::Maxine,
            ..Default::default()
        };
        let deepfilter = BroadcastState::default();
        for mut state in [off, deepfilter] {
            let backend = MockBackend::new();
            set_dereverb(&backend, &mut state, false).unwrap();
            assert!(!state.maxine_dereverb);
            assert_eq!(*backend.maxine_effect_calls.borrow(), vec![false]);
            assert_eq!(backend.restarts.get(), 0);
            assert!(backend.set_default_sources.borrow().is_empty());
        }
    }
}
