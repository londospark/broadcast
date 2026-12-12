use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use anyhow::Result;
use serde_json::Value;

use crate::backend::PipeWireBackend;
use crate::pipewire::SinkInput;

/// Records all calls made to the backend for assertion.
#[derive(Debug, Default)]
pub struct MockBackend {
    pub pw_dump_result: RefCell<Vec<Value>>,
    pub sink_inputs: RefCell<Vec<SinkInput>>,
    pub sink_indices: RefCell<HashMap<String, u32>>,
    pub sinks: RefCell<Vec<Value>>,
    pub sources: RefCell<Vec<Value>>,
    pub default_sink_name: RefCell<String>,
    pub default_source_name: RefCell<String>,
    /// Tracks (input_id, sink_name) for each move_sink_input call.
    pub moved_inputs: RefCell<Vec<(u32, String)>>,
    /// Tracks (node_id, param_type, param_value) for each set_param call.
    pub set_params: RefCell<Vec<(u64, String, String)>>,
    /// Tracks input_ids that were unmuted.
    pub unmuted_inputs: RefCell<Vec<u32>>,
    /// Tracks source names set as default.
    pub set_default_sources: RefCell<Vec<String>>,
    /// Tracks (source_name, muted) for each set_source_mute call.
    pub source_mutes: RefCell<Vec<(String, bool)>>,
    /// Tracks the `enabled` argument of each set_maxine_enabled call.
    pub maxine_enabled_calls: RefCell<Vec<bool>>,
    /// When set, set_maxine_enabled fails with this message.
    pub maxine_enable_error: RefCell<Option<String>>,
    /// Tracks the `dereverb` argument of each set_maxine_effect call.
    pub maxine_effect_calls: RefCell<Vec<bool>>,
    /// Counts restart_pipewire calls.
    pub restarts: Cell<u32>,
}

impl MockBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PipeWireBackend for MockBackend {
    fn pw_dump(&self) -> Result<Vec<Value>> {
        Ok(self.pw_dump_result.borrow().clone())
    }

    fn list_sink_inputs(&self) -> Result<Vec<SinkInput>> {
        Ok(self.sink_inputs.borrow().clone())
    }

    fn get_sink_index(&self, node_name: &str) -> Result<Option<u32>> {
        Ok(self.sink_indices.borrow().get(node_name).copied())
    }

    fn move_sink_input(&self, input_id: u32, sink_name: &str) -> Result<()> {
        self.moved_inputs
            .borrow_mut()
            .push((input_id, sink_name.to_string()));
        Ok(())
    }

    fn set_param(&self, node_id: u64, param_type: &str, param_value: &str) -> Result<()> {
        self.set_params.borrow_mut().push((
            node_id,
            param_type.to_string(),
            param_value.to_string(),
        ));
        Ok(())
    }

    fn get_default_sink(&self) -> Result<String> {
        Ok(self.default_sink_name.borrow().clone())
    }

    fn get_default_source(&self) -> Result<String> {
        Ok(self.default_source_name.borrow().clone())
    }

    fn set_default_source(&self, source_name: &str) -> Result<()> {
        self.set_default_sources
            .borrow_mut()
            .push(source_name.to_string());
        *self.default_source_name.borrow_mut() = source_name.to_string();
        Ok(())
    }

    fn list_sinks(&self) -> Result<Vec<Value>> {
        Ok(self.sinks.borrow().clone())
    }

    fn list_sources(&self) -> Result<Vec<Value>> {
        Ok(self.sources.borrow().clone())
    }

    fn set_source_mute(&self, source_name: &str, muted: bool) -> Result<()> {
        self.source_mutes
            .borrow_mut()
            .push((source_name.to_string(), muted));
        Ok(())
    }

    fn ensure_sink_input_unmuted(&self, input_id: u32) -> Result<()> {
        self.unmuted_inputs.borrow_mut().push(input_id);
        Ok(())
    }

    fn set_maxine_enabled(&self, enabled: bool) -> Result<bool> {
        self.maxine_enabled_calls.borrow_mut().push(enabled);
        match self.maxine_enable_error.borrow().as_ref() {
            Some(msg) => anyhow::bail!("{msg}"),
            None => Ok(true),
        }
    }

    fn set_maxine_effect(&self, dereverb: bool) -> Result<()> {
        self.maxine_effect_calls.borrow_mut().push(dereverb);
        Ok(())
    }

    fn restart_pipewire(&self) -> Result<()> {
        self.restarts.set(self.restarts.get() + 1);
        Ok(())
    }
}
