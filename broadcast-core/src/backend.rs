use anyhow::{Context, Result};
use std::process::Command;

use crate::pipewire::{self, SinkInput};

/// Abstraction over PipeWire/PulseAudio system commands.
/// Real implementation calls pw-dump, pactl, pw-cli, wpctl.
/// Test implementation returns canned data.
pub trait PipeWireBackend {
    /// Get all PipeWire objects as JSON (pw-dump).
    fn pw_dump(&self) -> Result<Vec<serde_json::Value>>;
    /// List all sink inputs (pactl list sink-inputs).
    fn list_sink_inputs(&self) -> Result<Vec<SinkInput>>;
    /// Get the PulseAudio sink index for a node name.
    fn get_sink_index(&self, node_name: &str) -> Result<Option<u32>>;
    /// Move a sink-input to a different sink, addressed by node.name.
    ///
    /// Targeting by name rather than a pre-resolved numeric index matters:
    /// PipeWire virtual/loopback sinks (like broadcast's own filter sink)
    /// are not always present in `pactl list sinks`'s enumeration — pactl
    /// appears to lazily register them there only after they've handled
    /// some traffic — even though `pactl` can address them by name
    /// immediately and correctly. Resolving to an index first and moving by
    /// index would then fail with "sink not found" on a filter sink that
    /// works fine and genuinely exists.
    fn move_sink_input(&self, input_id: u32, sink_name: &str) -> Result<()>;
    /// Set a PipeWire node parameter (pw-cli set-param).
    fn set_param(&self, node_id: u64, param_type: &str, param_value: &str) -> Result<()>;
    /// Get the default audio sink name.
    fn get_default_sink(&self) -> Result<String>;
    /// Get the current default audio source node name.
    fn get_default_source(&self) -> Result<String>;
    /// Set the default audio source by node name (pactl set-default-source).
    fn set_default_source(&self, source_name: &str) -> Result<()>;
    /// Mute or unmute an audio source by node name (pactl set-source-mute).
    fn set_source_mute(&self, source_name: &str, muted: bool) -> Result<()>;
    /// List all sinks as JSON (pactl list sinks).
    fn list_sinks(&self) -> Result<Vec<serde_json::Value>>;
    /// List all sources as JSON (pactl list sources).
    fn list_sources(&self) -> Result<Vec<serde_json::Value>>;
    /// Ensure a sink-input is unmuted and at full volume.
    fn ensure_sink_input_unmuted(&self, input_id: u32) -> Result<()>;
    /// Load or unload the Maxine filter chains; returns true when PipeWire
    /// was restarted. See `pipewire::set_maxine_enabled`.
    fn set_maxine_enabled(&self, enabled: bool) -> Result<bool>;
    /// Record which Maxine effect to load (dereverb_denoiser or the plain
    /// denoiser). Takes effect at PipeWire's next start.
    fn set_maxine_effect(&self, dereverb: bool) -> Result<()>;
    /// Restart PipeWire and wait for a hardware sink to come back.
    fn restart_pipewire(&self) -> Result<()>;
}

/// Real implementation that shells out to pw-dump, pactl, pw-cli, wpctl.
pub struct RealBackend;

impl PipeWireBackend for RealBackend {
    fn pw_dump(&self) -> Result<Vec<serde_json::Value>> {
        let output = Command::new("pw-dump")
            .output()
            .context("Failed to run pw-dump")?;
        let objects: Vec<serde_json::Value> =
            serde_json::from_slice(&output.stdout).context("Failed to parse pw-dump JSON")?;
        Ok(objects)
    }

    fn list_sink_inputs(&self) -> Result<Vec<SinkInput>> {
        let output = Command::new("pactl")
            .args(["--format=json", "list", "sink-inputs"])
            .output()
            .context("Failed to run pactl list sink-inputs")?;

        if !output.status.success() {
            anyhow::bail!("pactl list sink-inputs failed");
        }

        let items: Vec<serde_json::Value> =
            serde_json::from_slice(&output.stdout).unwrap_or_default();

        Ok(pipewire::parse_sink_inputs(&items))
    }

    fn get_sink_index(&self, node_name: &str) -> Result<Option<u32>> {
        let sinks = self.list_sinks()?;
        Ok(pipewire::find_sink_index_in(&sinks, node_name))
    }

    fn move_sink_input(&self, input_id: u32, sink_name: &str) -> Result<()> {
        let status = Command::new("pactl")
            .args(["move-sink-input", &input_id.to_string(), sink_name])
            .status()
            .context("Failed to run pactl move-sink-input")?;

        if !status.success() {
            anyhow::bail!("pactl move-sink-input failed for input {input_id} → sink {sink_name}");
        }
        Ok(())
    }

    fn set_param(&self, node_id: u64, param_type: &str, param_value: &str) -> Result<()> {
        let output = Command::new("pw-cli")
            .args(["set-param", &node_id.to_string(), param_type, param_value])
            .output()
            .context("Failed to run pw-cli set-param")?;
        // pw-cli reports a rejected param on stderr and still exits 0 for
        // some failures, so check both.
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() || stderr.contains("Error") {
            anyhow::bail!(
                "pw-cli set-param {node_id} {param_type} failed: {}",
                stderr.trim()
            );
        }
        Ok(())
    }

    fn get_default_sink(&self) -> Result<String> {
        let output = Command::new("wpctl")
            .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
            .output()
            .context("Failed to run wpctl inspect")?;
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(pipewire::parse_default_sink(&text))
    }

    fn get_default_source(&self) -> Result<String> {
        let output = Command::new("pactl")
            .args(["info"])
            .output()
            .context("Failed to run pactl info")?;
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Default Source: ") {
                return Ok(rest.trim().to_string());
            }
        }
        Ok(String::new())
    }

    fn set_default_source(&self, source_name: &str) -> Result<()> {
        let status = Command::new("pactl")
            .args(["set-default-source", source_name])
            .status()
            .context("Failed to run pactl set-default-source")?;
        if !status.success() {
            anyhow::bail!("pactl set-default-source failed for '{source_name}'");
        }
        Ok(())
    }

    fn set_source_mute(&self, source_name: &str, muted: bool) -> Result<()> {
        let state = if muted { "1" } else { "0" };
        let status = Command::new("pactl")
            .args(["set-source-mute", source_name, state])
            .status()
            .context("Failed to run pactl set-source-mute")?;
        if !status.success() {
            anyhow::bail!("pactl set-source-mute failed for '{source_name}'");
        }
        Ok(())
    }

    fn list_sinks(&self) -> Result<Vec<serde_json::Value>> {
        let output = Command::new("pactl")
            .args(["--format=json", "list", "sinks"])
            .output()
            .context("Failed to run pactl list sinks")?;
        let sinks: Vec<serde_json::Value> =
            serde_json::from_slice(&output.stdout).unwrap_or_default();
        Ok(sinks)
    }

    fn list_sources(&self) -> Result<Vec<serde_json::Value>> {
        let output = Command::new("pactl")
            .args(["--format=json", "list", "sources"])
            .output()
            .context("Failed to run pactl list sources")?;
        let sources: Vec<serde_json::Value> =
            serde_json::from_slice(&output.stdout).unwrap_or_default();
        Ok(sources)
    }

    fn ensure_sink_input_unmuted(&self, input_id: u32) -> Result<()> {
        let id_str = input_id.to_string();
        Command::new("pactl")
            .args(["set-sink-input-mute", &id_str, "0"])
            .status()
            .context("Failed to unmute sink-input")?;
        Command::new("pactl")
            .args(["set-sink-input-volume", &id_str, "100%"])
            .status()
            .context("Failed to set sink-input volume")?;
        Ok(())
    }

    fn set_maxine_enabled(&self, enabled: bool) -> Result<bool> {
        pipewire::set_maxine_enabled(enabled)
    }

    fn set_maxine_effect(&self, dereverb: bool) -> Result<()> {
        pipewire::write_maxine_effect(dereverb)
    }

    fn restart_pipewire(&self) -> Result<()> {
        pipewire::restart_pipewire();
        pipewire::wait_for_hardware_sink();
        Ok(())
    }
}
