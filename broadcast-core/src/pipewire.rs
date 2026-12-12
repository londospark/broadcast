use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::backend::{PipeWireBackend, RealBackend};

/// A PipeWire node as reported by pw-dump.
#[derive(Debug, Clone, Deserialize)]
pub struct PwNode {
    pub id: u32,
    #[serde(default)]
    pub info: Option<PwNodeInfo>,
    #[serde(rename = "type")]
    pub node_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PwNodeInfo {
    pub props: Option<serde_json::Value>,
    pub params: Option<serde_json::Value>,
}

/// A PulseAudio sink-input (app stream routed to a sink).
#[derive(Debug, Clone)]
pub struct SinkInput {
    pub id: u32,
    pub sink_name: String,
    pub client_name: String,
    pub app_binary: String,
    pub media_name: String,
    /// PipeWire node.name (e.g. "broadcast_filter_output" for filter chain playback)
    pub node_name: String,
}

/// An available audio device (sink or source) with a user-friendly description.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioDevice {
    /// PipeWire node.name (stable identifier, e.g. "alsa_output.pci-0000_0c_00.4.analog-stereo")
    pub name: String,
    /// Human-readable description (e.g. "Starship/Matisse HD Audio Controller Analog Stereo")
    pub description: String,
}

pub fn is_broadcast_virtual_sink(name: &str) -> bool {
    matches!(name, "broadcast_filter_sink" | "broadcast_maxine_sink")
}

pub fn is_broadcast_virtual_source(name: &str) -> bool {
    matches!(name, "deepfilter_mic" | "maxine_mic")
}

/// `application.process.binary` can arrive as e.g. "brave (deleted)" when
/// the executable on disk was replaced (an upgrade) after the process
/// launched — `/proc/<pid>/exe` then resolves with that suffix. Strip it
/// and lowercase, so app-route lookups keep matching across an upgrade
/// instead of silently falling back to the default route.
pub fn normalize_binary(binary: &str) -> String {
    binary
        .strip_suffix(" (deleted)")
        .unwrap_or(binary)
        .trim()
        .to_lowercase()
}

/// Parse pactl JSON sinks into a list of available hardware output devices,
/// filtering out broadcast filter sinks and virtual sinks.
///
/// A flaky ALSA/HDMI device can make WirePlumber register the same
/// node.name over and over as it repeatedly fails to start and gets
/// recreated (seen in the wild: hundreds of duplicate entries for one
/// physical port) — node.name is the actual routing identifier, so only
/// one entry per name is ever meaningful here regardless of how many
/// stale duplicates the backend reports.
pub fn parse_sinks_as_devices(
    sinks: &[serde_json::Value],
    filter_sink_name: &str,
) -> Vec<AudioDevice> {
    let mut devices = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for sink in sinks {
        let props = sink.get("properties").and_then(|v| v.as_object());
        let name = props
            .and_then(|p| p.get("node.name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name.is_empty() || name == filter_sink_name || is_broadcast_virtual_sink(name) {
            continue;
        }
        let media_class = props
            .and_then(|p| p.get("media.class"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if media_class.contains("Virtual") {
            continue;
        }
        if !seen.insert(name.to_string()) {
            continue;
        }
        let description = props
            .and_then(|p| p.get("node.description"))
            .and_then(|v| v.as_str())
            .or_else(|| sink.get("description").and_then(|v| v.as_str()))
            .or_else(|| {
                props
                    .and_then(|p| p.get("node.nick"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or(name)
            .to_string();
        devices.push(AudioDevice {
            name: name.to_string(),
            description,
        });
    }
    devices
}

/// Parse pactl JSON sources into a list of available hardware input devices,
/// filtering out monitors, virtual sources, and broadcast filter sources.
///
/// Deduped by node.name — see `parse_sinks_as_devices` for why.
pub fn parse_sources_as_devices(sources: &[serde_json::Value]) -> Vec<AudioDevice> {
    let mut devices = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for source in sources {
        let props = source.get("properties").and_then(|v| v.as_object());
        let name = props
            .and_then(|p| p.get("node.name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let media_class = props
            .and_then(|p| p.get("media.class"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Skip monitor sources (they mirror sink output) and virtual sources
        if media_class.contains("Virtual") {
            continue;
        }
        // Skip monitor sources — they have media.class "Audio/Sink" rather than "Audio/Source"
        if media_class.contains("Sink") {
            continue;
        }
        // Skip the filtered virtual microphones exported by the broadcast stack.
        if is_broadcast_virtual_source(name) {
            continue;
        }
        if !seen.insert(name.to_string()) {
            continue;
        }
        let description = props
            .and_then(|p| p.get("node.description"))
            .and_then(|v| v.as_str())
            .or_else(|| source.get("description").and_then(|v| v.as_str()))
            .or_else(|| {
                props
                    .and_then(|p| p.get("node.nick"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or(name)
            .to_string();
        devices.push(AudioDevice {
            name: name.to_string(),
            description,
        });
    }
    devices
}

/// Names of muted ALSA capture nodes in a `pactl list sources` payload.
///
/// Only `alsa_input.*` nodes are considered. When the default source is a
/// filter chain's output (the clean mic), the ALSA device underneath feeds it
/// and muting that device is invisible everywhere else: the filtered source
/// still reports itself as live and unmuted while it emits digital silence,
/// and WirePlumber persists the mute per route, so it survives reboots.
/// Bluetooth and virtual sources are not part of that path and are ignored.
pub fn muted_alsa_sources(sources: &[serde_json::Value]) -> Vec<String> {
    sources
        .iter()
        .filter_map(|source| {
            let name = source.get("name")?.as_str()?;
            let muted = source
                .get("mute")
                .and_then(|m| m.as_bool())
                .unwrap_or(false);
            (muted && name.starts_with("alsa_input.")).then(|| name.to_string())
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Pure parsing / search functions (no I/O, fully testable)
// ---------------------------------------------------------------------------

/// Search pw-dump JSON objects for a node ID by node.name.
/// The `object.serial` of the node named `node_name`. pipewire-pulse uses
/// the serial — not the node id — as a sink's pactl index, so this is what
/// a sink-input's `sink` field is compared against.
pub fn find_node_serial_in(objects: &[serde_json::Value], node_name: &str) -> Option<u32> {
    objects
        .iter()
        .filter(|o| o.get("type").and_then(|t| t.as_str()) == Some("PipeWire:Interface:Node"))
        .filter_map(|o| o.pointer("/info/props").and_then(|p| p.as_object()))
        .find(|props| props.get("node.name").and_then(|v| v.as_str()) == Some(node_name))
        .and_then(|props| props.get("object.serial"))
        .and_then(|v| v.as_u64())
        .and_then(|serial| u32::try_from(serial).ok())
}

pub fn find_node_id_in(objects: &[serde_json::Value], node_name: &str) -> Option<u32> {
    for obj in objects {
        if obj.get("type").and_then(|t| t.as_str()) == Some("PipeWire:Interface:Node") {
            if let Some(props) = obj.pointer("/info/props").and_then(|p| p.as_object()) {
                if props.get("node.name").and_then(|v| v.as_str()) == Some(node_name) {
                    if let Some(id) = obj.get("id").and_then(|v| v.as_u64()) {
                        return Some(id as u32);
                    }
                }
            }
        }
    }
    None
}

/// Parse pactl JSON sink-input items into `SinkInput` structs.
pub fn parse_sink_inputs(items: &[serde_json::Value]) -> Vec<SinkInput> {
    let mut inputs = Vec::new();
    for item in items {
        let id = item.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let sink_name = item
            .get("sink")
            .and_then(|v| v.as_u64())
            .map(|v| v.to_string())
            .unwrap_or_default();

        let props = item.get("properties").and_then(|v| v.as_object());
        let client_name = props
            .and_then(|p| p.get("application.name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let app_binary = props
            .and_then(|p| p.get("application.process.binary"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let media_name = props
            .and_then(|p| p.get("media.name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let node_name = props
            .and_then(|p| p.get("node.name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        inputs.push(SinkInput {
            id,
            sink_name,
            client_name,
            app_binary,
            media_name,
            node_name,
        });
    }
    inputs
}

/// Parse the node.name from wpctl inspect output.
pub fn parse_default_sink(text: &str) -> String {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("node.name") {
            if let Some(val) = line.split('=').nth(1) {
                return val.trim().trim_matches('"').to_string();
            }
        }
    }
    "default".to_string()
}

/// Search pactl JSON sinks for the index matching a given node.name.
pub fn find_sink_index_in(sinks: &[serde_json::Value], node_name: &str) -> Option<u32> {
    for sink in sinks {
        let props = sink.get("properties").and_then(|v| v.as_object());
        let name = props
            .and_then(|p| p.get("node.name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name == node_name {
            if let Some(idx) = sink.get("index").and_then(|v| v.as_u64()) {
                return Some(idx as u32);
            }
        }
    }
    None
}

/// The directories Maxine filter configs move between: PipeWire's
/// `pipewire.conf.d` (loaded) and broadcast's own `maxine.saved` (parked).
pub fn maxine_conf_dirs() -> (std::path::PathBuf, std::path::PathBuf) {
    let home = std::env::var("HOME").unwrap_or_default();
    let conf_dir = std::path::PathBuf::from(&home).join(".config/pipewire");
    (
        conf_dir.join("pipewire.conf.d"),
        conf_dir.join("maxine.saved"),
    )
}

/// True for the config file names broadcast writes for the Maxine backend.
pub fn is_maxine_conf_name(name: &str) -> bool {
    name.starts_with("50-maxine-") && name.ends_with(".conf")
}

/// Move every Maxine config from `from` into `to`, overwriting what is there.
/// Returns true when at least one file moved.
fn move_maxine_configs(from: &std::path::Path, to: &std::path::Path) -> Result<bool> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(false);
    };
    let mut moved = false;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if !is_maxine_conf_name(&name) {
            continue;
        }
        std::fs::create_dir_all(to)?;
        let src = entry.path();
        let dst = to.join(name.as_ref());
        std::fs::rename(&src, &dst)
            .or_else(|_| std::fs::copy(&src, &dst).and_then(|_| std::fs::remove_file(&src)))
            .map_err(|e| {
                anyhow::anyhow!("failed to move {} to {}: {e}", src.display(), dst.display())
            })?;
        moved = true;
    }
    Ok(moved)
}

/// Enable or disable the Maxine filter chains by moving the 50-maxine-*.conf
/// files between pipewire.conf.d and maxine.saved, restarting PipeWire when
/// that changes what it loads.
///
/// Disabling is what releases GPU memory. The LADSPA plugin keeps its
/// TensorRT engines (and the process's CUDA context) for the lifetime of the
/// PipeWire daemon — see the effect cache in maxine_ladspa.c — so the only
/// way to hand that VRAM back is a PipeWire that starts without the Maxine
/// configs. Disabling therefore also restarts PipeWire when nothing moved
/// but the running daemon still holds GPU memory, e.g. after an
/// `install-config` removed the configs without `--apply`.
///
/// Returns true when PipeWire was restarted.
pub fn set_maxine_enabled(enabled: bool) -> Result<bool> {
    if enabled && !crate::is_maxine_available() {
        anyhow::bail!("Maxine plugin not found; install broadcast-maxine-ladspa and models");
    }

    let (conf_d, saved) = maxine_conf_dirs();
    let moved = if enabled {
        move_maxine_configs(&saved, &conf_d)?
    } else {
        move_maxine_configs(&conf_d, &saved)?
    };

    let stale_gpu_memory = !enabled && pipewire_holds_gpu();
    if !moved && !stale_gpu_memory {
        return Ok(false);
    }

    restart_pipewire();

    // WirePlumber re-enumerates ALSA cards asynchronously after restarting, so
    // the hardware sink is briefly absent from `pactl list sinks` right after
    // the restarts above return. Callers (e.g. apply_routes) need the hardware
    // sink to exist immediately after this function returns, so wait for it.
    wait_for_hardware_sink();

    Ok(true)
}

/// Contents of the env file that tells the Maxine plugin which effect to
/// load (see NVAFX_EFFECT in maxine_ladspa.c). Kept apart from the
/// generated pipewire-maxine.env, which its ExecStartPre script rewrites
/// on every PipeWire start.
pub fn maxine_effect_env(dereverb: bool) -> String {
    let effect = if dereverb {
        "dereverb_denoiser"
    } else {
        "denoiser"
    };
    format!("NVAFX_EFFECT={effect}\n")
}

/// PipeWire's systemd drop-in: generate the Maxine paths before each start
/// and load them, plus the effect choice. Both env files are optional.
pub const MAXINE_ENV_DROPIN: &str = r#"[Service]
# Generate Maxine paths dynamically and keep the env file optional.
ExecStartPre=-%h/.config/systemd/user/generate_maxine_env.sh
EnvironmentFile=-%h/.config/systemd/user/pipewire-maxine.env
# Written by `broadcast-ctl set-dereverb`: which Maxine effect to load.
EnvironmentFile=-%h/.config/systemd/user/pipewire-maxine-effect.env
"#;

fn user_systemd_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    std::path::PathBuf::from(home).join(".config/systemd/user")
}

/// Write the effect env file and the drop-in that loads it. Takes effect
/// at PipeWire's next start.
pub fn write_maxine_effect(dereverb: bool) -> Result<()> {
    let dir = user_systemd_dir();
    let dropin_dir = dir.join("pipewire.service.d");
    std::fs::create_dir_all(&dropin_dir)?;
    std::fs::write(
        dir.join("pipewire-maxine-effect.env"),
        maxine_effect_env(dereverb),
    )?;
    std::fs::write(dropin_dir.join("maxine-env.conf"), MAXINE_ENV_DROPIN)?;
    Ok(())
}

/// Restart the PipeWire user services, best-effort.
pub fn restart_pipewire() {
    // install-config rewrites PipeWire's systemd drop-in, so pick that up.
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    // reset-failed every unit, not just pipewire: a few toggles in quick
    // succession trip systemd's start limit, and WirePlumber is the one that
    // then stays down, leaving no session manager and no audio routing.
    for args in [
        ["--user", "reset-failed", "pipewire"],
        ["--user", "reset-failed", "pipewire-pulse"],
        ["--user", "reset-failed", "wireplumber"],
        ["--user", "restart", "pipewire"],
        ["--user", "restart", "pipewire-pulse"],
        ["--user", "restart", "wireplumber"],
    ] {
        let _ = std::process::Command::new("systemctl").args(args).status();
    }
}

/// PID of the running PipeWire daemon, from systemd.
fn pipewire_pid() -> Option<u32> {
    let out = std::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            "--property=MainPID",
            "--value",
            "pipewire.service",
        ])
        .output()
        .ok()?;
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (pid != 0).then_some(pid)
}

/// True when the running PipeWire daemon has an NVIDIA device open, i.e. a
/// CUDA context is alive in it and holding VRAM. Reads /proc rather than
/// asking nvidia-smi, which can wake a runtime-suspended laptop GPU — this
/// runs on every `broadcast-ctl off` and `status --json` poll.
pub fn pipewire_holds_gpu() -> bool {
    let Some(pid) = pipewire_pid() else {
        return false;
    };
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    fds.flatten().any(|fd| {
        std::fs::read_link(fd.path())
            .map(|target| is_nvidia_device(&target))
            .unwrap_or(false)
    })
}

/// True for the NVIDIA character devices a CUDA context keeps open
/// (/dev/nvidia0, /dev/nvidiactl, /dev/nvidia-uvm, ...).
pub fn is_nvidia_device(path: &std::path::Path) -> bool {
    path.to_str().is_some_and(|p| p.starts_with("/dev/nvidia"))
}

/// GPU memory in MiB that the running PipeWire daemon holds, per nvidia-smi.
/// `Some(0)` when it has no NVIDIA device open (nvidia-smi isn't run then);
/// `None` when the amount can't be determined.
pub fn pipewire_gpu_memory_mib() -> Option<u64> {
    if !pipewire_holds_gpu() {
        return Some(0);
    }
    let pid = pipewire_pid()?;
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(gpu_memory_for_pid(
        &String::from_utf8_lossy(&out.stdout),
        pid,
    ))
}

/// Sum the `used_memory` column of `nvidia-smi --query-compute-apps=pid,used_memory
/// --format=csv,noheader,nounits` output for one PID (one row per GPU).
pub fn gpu_memory_for_pid(nvidia_smi_csv: &str, pid: u32) -> u64 {
    nvidia_smi_csv
        .lines()
        .filter_map(|line| {
            let (row_pid, mem) = line.split_once(',')?;
            if row_pid.trim().parse::<u32>().ok()? != pid {
                return None;
            }
            mem.trim().parse::<u64>().ok()
        })
        .sum()
}

/// Poll `pactl` for a real (non-filter, non-virtual) hardware sink, briefly,
/// to ride out the window after a PipeWire/WirePlumber restart during which
/// ALSA cards haven't been re-enumerated yet. Best-effort: gives up silently
/// after the timeout so callers still get their normal "not found" error
/// instead of hanging indefinitely.
pub fn wait_for_hardware_sink() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        let sinks = RealBackend.list_sinks().unwrap_or_default();
        let found = sinks.iter().any(|sink| {
            let props = sink.get("properties").and_then(|v| v.as_object());
            let name = props
                .and_then(|p| p.get("node.name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if name.is_empty() || is_broadcast_virtual_sink(name) {
                return false;
            }
            let media_class = props
                .and_then(|p| p.get("media.class"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            media_class.is_empty() || !media_class.contains("Virtual")
        });
        if found || std::time::Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------------
// Convenience wrappers using RealBackend (preserve original public API)
// ---------------------------------------------------------------------------

/// Get all PipeWire objects as JSON via pw-dump.
pub fn pw_dump() -> Result<Vec<serde_json::Value>> {
    RealBackend.pw_dump()
}

/// Find PipeWire node IDs by node.name property.
pub fn find_node_id(node_name: &str) -> Result<Option<u32>> {
    let objects = RealBackend.pw_dump()?;
    Ok(find_node_id_in(&objects, node_name))
}

/// List all sink inputs (app audio output streams) via pactl.
pub fn list_sink_inputs() -> Result<Vec<SinkInput>> {
    RealBackend.list_sink_inputs()
}

/// Get the default sink name.
pub fn get_default_sink() -> Result<String> {
    RealBackend.get_default_sink()
}

/// Get the PulseAudio sink index for a node name.
pub fn get_sink_index(node_name: &str) -> Result<Option<u32>> {
    RealBackend.get_sink_index(node_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── gpu_memory_for_pid ─────────────────────────────────────────────

    #[test]
    fn test_gpu_memory_for_pid_matches_only_that_pid() {
        let csv = "1551304, 235\n2242542, 148\n2246263, 130\n";
        assert_eq!(gpu_memory_for_pid(csv, 2242542), 148);
        assert_eq!(gpu_memory_for_pid(csv, 42), 0);
    }

    #[test]
    fn test_gpu_memory_for_pid_sums_across_gpus() {
        assert_eq!(gpu_memory_for_pid("7, 100\n7, 50\n", 7), 150);
    }

    #[test]
    fn test_gpu_memory_for_pid_ignores_unparseable_rows() {
        assert_eq!(gpu_memory_for_pid("7, [N/A]\nnot a row\n\n", 7), 0);
    }

    #[test]
    fn test_is_nvidia_device() {
        use std::path::Path;
        assert!(is_nvidia_device(Path::new("/dev/nvidia0")));
        assert!(is_nvidia_device(Path::new("/dev/nvidia-uvm")));
        assert!(!is_nvidia_device(Path::new("/dev/snd/pcmC0D0c")));
        assert!(!is_nvidia_device(Path::new("socket:[12345]")));
    }

    // ── move_maxine_configs ────────────────────────────────────────────

    #[test]
    fn test_move_maxine_configs_moves_only_maxine_files() {
        let root = std::env::temp_dir().join(format!("broadcast_move_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (from, to) = (root.join("conf.d"), root.join("saved"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("50-maxine-input.conf"), "in").unwrap();
        std::fs::write(from.join("maxine-env.conf"), "env").unwrap();

        assert!(move_maxine_configs(&from, &to).unwrap());
        assert!(to.join("50-maxine-input.conf").exists());
        assert!(!from.join("50-maxine-input.conf").exists());
        assert!(from.join("maxine-env.conf").exists());
        // Nothing left to move the second time round.
        assert!(!move_maxine_configs(&from, &to).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── normalize_binary ───────────────────────────────────────────────

    #[test]
    fn test_normalize_binary_strips_deleted_suffix() {
        assert_eq!(normalize_binary("brave (deleted)"), "brave");
    }

    #[test]
    fn test_normalize_binary_lowercases() {
        assert_eq!(normalize_binary("Brave"), "brave");
    }

    #[test]
    fn test_normalize_binary_plain() {
        assert_eq!(normalize_binary("spotify"), "spotify");
    }

    // ── find_node_serial_in ────────────────────────────────────────────

    #[test]
    fn test_find_node_serial_in_uses_serial_not_id() {
        // Real pairs seen live: node id 58, serial (= pactl index) 75.
        let objects = vec![json!({
            "id": 58,
            "type": "PipeWire:Interface:Node",
            "info": { "props": {
                "node.name": "alsa_output.pci-0000_00_1f.3.analog-stereo",
                "object.serial": 75
            } }
        })];
        assert_eq!(
            find_node_serial_in(&objects, "alsa_output.pci-0000_00_1f.3.analog-stereo"),
            Some(75)
        );
        assert_eq!(find_node_serial_in(&objects, "missing"), None);
    }

    // ── find_node_id_in ────────────────────────────────────────────────

    #[test]
    fn test_find_node_id_in_found() {
        let objects = vec![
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
        ];
        assert_eq!(find_node_id_in(&objects, "broadcast_filter_sink"), Some(43));
    }

    #[test]
    fn test_find_node_id_in_not_found() {
        let objects = vec![json!({
            "id": 42,
            "type": "PipeWire:Interface:Node",
            "info": { "props": { "node.name": "some_other_node" } }
        })];
        assert_eq!(find_node_id_in(&objects, "nonexistent"), None);
    }

    #[test]
    fn test_find_node_id_in_wrong_type() {
        let objects = vec![
            json!({
                "id": 99,
                "type": "PipeWire:Interface:Link",
                "info": { "props": { "node.name": "broadcast_filter_sink" } }
            }),
            json!({
                "id": 43,
                "type": "PipeWire:Interface:Node",
                "info": { "props": { "node.name": "broadcast_filter_sink" } }
            }),
        ];
        // Should skip the Link and find the Node
        assert_eq!(find_node_id_in(&objects, "broadcast_filter_sink"), Some(43));
    }

    // ── parse_sink_inputs ──────────────────────────────────────────────

    #[test]
    fn test_parse_sink_inputs_basic() {
        let items = vec![
            json!({
                "index": 100,
                "sink": 5,
                "properties": {
                    "application.name": "Brave Browser",
                    "application.process.binary": "brave",
                    "media.name": "Playback",
                    "node.name": "Brave Browser"
                }
            }),
            json!({
                "index": 101,
                "sink": 8,
                "properties": {
                    "application.name": "Spotify",
                    "application.process.binary": "spotify",
                    "media.name": "Music",
                    "node.name": "Spotify"
                }
            }),
        ];
        let inputs = parse_sink_inputs(&items);
        assert_eq!(inputs.len(), 2);

        assert_eq!(inputs[0].id, 100);
        assert_eq!(inputs[0].sink_name, "5");
        assert_eq!(inputs[0].client_name, "Brave Browser");
        assert_eq!(inputs[0].app_binary, "brave");
        assert_eq!(inputs[0].media_name, "Playback");
        assert_eq!(inputs[0].node_name, "Brave Browser");

        assert_eq!(inputs[1].id, 101);
        assert_eq!(inputs[1].sink_name, "8");
        assert_eq!(inputs[1].app_binary, "spotify");
        assert_eq!(inputs[1].node_name, "Spotify");
    }

    #[test]
    fn test_parse_sink_inputs_empty() {
        let inputs = parse_sink_inputs(&[]);
        assert!(inputs.is_empty());
    }

    #[test]
    fn test_parse_sink_inputs_missing_props() {
        let items = vec![json!({
            "index": 200,
            "sink": 3
            // no "properties" key at all
        })];
        let inputs = parse_sink_inputs(&items);
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].id, 200);
        assert_eq!(inputs[0].client_name, "");
        assert_eq!(inputs[0].app_binary, "");
    }

    // ── parse_default_sink ─────────────────────────────────────────────

    #[test]
    fn test_parse_default_sink() {
        let text = r#"
  id 48, type PipeWire:Interface:Node
    media.class = "Audio/Sink"
    node.name = "alsa_output.pci-0000_00_1f.3.analog-stereo"
    node.nick = "ALC295 Analog"
"#;
        assert_eq!(
            parse_default_sink(text),
            "alsa_output.pci-0000_00_1f.3.analog-stereo"
        );
    }

    #[test]
    fn test_parse_default_sink_missing() {
        let text = "id 48, type PipeWire:Interface:Node\n  media.class = Audio/Sink\n";
        assert_eq!(parse_default_sink(text), "default");
    }

    // ── find_sink_index_in ─────────────────────────────────────────────

    #[test]
    fn test_find_sink_index_in_found() {
        let sinks = vec![
            json!({
                "index": 5,
                "properties": {
                    "node.name": "alsa_output.pci-0000_00_1f.3.analog-stereo",
                    "media.class": "Audio/Sink"
                }
            }),
            json!({
                "index": 8,
                "properties": {
                    "node.name": "broadcast_filter_sink",
                    "media.class": "Audio/Sink"
                }
            }),
        ];
        assert_eq!(find_sink_index_in(&sinks, "broadcast_filter_sink"), Some(8));
    }

    #[test]
    fn test_find_sink_index_in_not_found() {
        let sinks = vec![json!({
            "index": 5,
            "properties": {
                "node.name": "alsa_output.pci-0000_00_1f.3.analog-stereo",
                "media.class": "Audio/Sink"
            }
        })];
        assert_eq!(find_sink_index_in(&sinks, "nonexistent_sink"), None);
    }

    // ── parse_sinks_as_devices ─────────────────────────────────────────

    #[test]
    fn test_parse_sinks_as_devices_filters_correctly() {
        let sinks = vec![
            json!({
                "index": 42,
                "properties": {
                    "node.name": "broadcast_filter_sink",
                    "node.description": "Broadcast Filter",
                    "media.class": "Audio/Sink"
                }
            }),
            json!({
                "index": 43,
                "properties": {
                    "node.name": "broadcast_maxine_sink",
                    "node.description": "Broadcast Filter (Maxine)",
                    "media.class": "Audio/Sink"
                }
            }),
            json!({
                "index": 71,
                "properties": {
                    "node.name": "alsa_output.pci-0000_0a_00.1.hdmi-stereo",
                    "node.description": "GPU HDMI",
                    "media.class": "Audio/Sink"
                }
            }),
            json!({
                "index": 75,
                "properties": {
                    "node.name": "alsa_output.pci-0000_0c_00.4.analog-stereo",
                    "node.description": "Motherboard Audio",
                    "media.class": "Audio/Sink"
                }
            }),
            json!({
                "index": 12,
                "properties": {
                    "node.name": "virtual_sink",
                    "node.description": "Virtual Sink",
                    "media.class": "Audio/Sink/Virtual"
                }
            }),
        ];
        let devices = parse_sinks_as_devices(&sinks, "broadcast_filter_sink");
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "alsa_output.pci-0000_0a_00.1.hdmi-stereo");
        assert_eq!(devices[0].description, "GPU HDMI");
        assert_eq!(
            devices[1].name,
            "alsa_output.pci-0000_0c_00.4.analog-stereo"
        );
        assert_eq!(devices[1].description, "Motherboard Audio");
    }

    #[test]
    fn test_parse_sinks_as_devices_dedups_by_node_name() {
        // A flaky HDMI/ALSA device can make WirePlumber re-register the
        // same node.name many times over (seen in the wild: hundreds of
        // duplicates for one physical port) — only one entry should ever
        // surface per name.
        let mut sinks = Vec::new();
        for i in 0..50 {
            sinks.push(json!({
                "index": 1000 + i,
                "properties": {
                    "node.name": "alsa_output.pci-0000_0a_00.1.hdmi-stereo",
                    "node.description": "GB203 HDMI",
                    "media.class": "Audio/Sink"
                }
            }));
        }
        sinks.push(json!({
            "index": 2000,
            "properties": {
                "node.name": "alsa_output.pci-0000_0c_00.4.analog-stereo",
                "node.description": "Motherboard Audio",
                "media.class": "Audio/Sink"
            }
        }));
        let devices = parse_sinks_as_devices(&sinks, "broadcast_filter_sink");
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "alsa_output.pci-0000_0a_00.1.hdmi-stereo");
        assert_eq!(
            devices[1].name,
            "alsa_output.pci-0000_0c_00.4.analog-stereo"
        );
    }

    #[test]
    fn test_parse_sinks_as_devices_empty() {
        let devices = parse_sinks_as_devices(&[], "broadcast_filter_sink");
        assert!(devices.is_empty());
    }

    #[test]
    fn test_parse_sinks_description_fallback_chain() {
        let sinks = vec![
            // Has node.description → use it
            json!({
                "properties": {
                    "node.name": "sink_a",
                    "node.description": "Friendly A",
                    "node.nick": "Nick A",
                    "media.class": "Audio/Sink"
                },
                "description": "Top-level A"
            }),
            // Missing node.description → fall back to top-level description
            json!({
                "properties": {
                    "node.name": "sink_b",
                    "node.nick": "Nick B",
                    "media.class": "Audio/Sink"
                },
                "description": "Top-level B"
            }),
            // Missing both → fall back to node.nick
            json!({
                "properties": {
                    "node.name": "sink_c",
                    "node.nick": "Nick C",
                    "media.class": "Audio/Sink"
                }
            }),
            // Only node.name → use it as last resort
            json!({
                "properties": {
                    "node.name": "sink_d",
                    "media.class": "Audio/Sink"
                }
            }),
        ];
        let devices = parse_sinks_as_devices(&sinks, "");
        assert_eq!(devices.len(), 4);
        assert_eq!(devices[0].description, "Friendly A");
        assert_eq!(devices[1].description, "Top-level B");
        assert_eq!(devices[2].description, "Nick C");
        assert_eq!(devices[3].description, "sink_d");
    }

    // ── parse_sources_as_devices ───────────────────────────────────────

    #[test]
    fn test_parse_sources_as_devices_filters_correctly() {
        let sources = vec![
            json!({
                "index": 41,
                "properties": {
                    "node.name": "deepfilter_mic",
                    "node.description": "Clean Mic (DeepFilter)",
                    "media.class": "Audio/Source"
                }
            }),
            json!({
                "index": 42,
                "properties": {
                    "node.name": "maxine_mic",
                    "node.description": "Clean Mic (Maxine)",
                    "media.class": "Audio/Source"
                }
            }),
            json!({
                "index": 71,
                "properties": {
                    "node.name": "alsa_output.pci-0000_0a_00.1.hdmi-stereo",
                    "node.description": "Monitor of GPU HDMI",
                    "media.class": "Audio/Sink"
                }
            }),
            json!({
                "index": 76,
                "properties": {
                    "node.name": "alsa_input.pci-0000_0c_00.4.analog-stereo",
                    "node.description": "Motherboard Mic",
                    "media.class": "Audio/Source"
                }
            }),
        ];
        let devices = parse_sources_as_devices(&sources);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "alsa_input.pci-0000_0c_00.4.analog-stereo");
        assert_eq!(devices[0].description, "Motherboard Mic");
    }

    #[test]
    fn test_parse_sources_as_devices_empty() {
        let devices = parse_sources_as_devices(&[]);
        assert!(devices.is_empty());
    }

    #[test]
    fn test_parse_sources_as_devices_dedups_by_node_name() {
        let mut sources = Vec::new();
        for i in 0..10 {
            sources.push(json!({
                "index": 1000 + i,
                "properties": {
                    "node.name": "alsa_input.pci-0000_0c_00.4.analog-stereo",
                    "node.description": "Motherboard Mic",
                    "media.class": "Audio/Source"
                }
            }));
        }
        let devices = parse_sources_as_devices(&sources);
        assert_eq!(devices.len(), 1);
    }

    #[test]
    fn test_maxine_effect_env_names_the_plugin_effect() {
        assert_eq!(maxine_effect_env(true), "NVAFX_EFFECT=dereverb_denoiser\n");
        assert_eq!(maxine_effect_env(false), "NVAFX_EFFECT=denoiser\n");
    }

    #[test]
    fn test_dropin_loads_the_effect_env_after_the_generated_one() {
        let generated = MAXINE_ENV_DROPIN
            .find("EnvironmentFile=-%h/.config/systemd/user/pipewire-maxine.env")
            .expect("generated env");
        let effect = MAXINE_ENV_DROPIN
            .find("EnvironmentFile=-%h/.config/systemd/user/pipewire-maxine-effect.env")
            .expect("effect env, optional");
        assert!(generated < effect);
    }
}
