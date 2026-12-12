use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

const STATE_DIR: &str = ".local/state/broadcast";
const STATE_FILE: &str = "config.json";
const LOCK_FILE: &str = "lock";

/// Exclusive advisory lock (flock) that serialises broadcast's
/// read-modify-write of the state file and the PipeWire changes that go with
/// it, across processes: the CLI, the GUI, the Omarchy panel and bar widget
/// can all toggle at once, and two interleaved toggles each restart PipeWire
/// and save whichever state they loaded last. Released on drop.
#[derive(Debug)]
pub struct StateLock {
    _file: fs::File,
}

impl StateLock {
    /// Block until the lock is held.
    pub fn acquire() -> Result<Self> {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        Self::acquire_at(&PathBuf::from(home).join(STATE_DIR).join(LOCK_FILE))
    }

    pub fn acquire_at(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("Failed to create state directory")?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("Failed to open lock file {}", path.display()))?;
        file.lock().context("Failed to lock broadcast state")?;
        Ok(Self { _file: file })
    }
}

fn default_maxine_intensity() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

/// The noise suppression backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// DeepFilterNet LADSPA plugin — CPU-based, works on any hardware.
    #[default]
    DeepFilter,
    /// NVIDIA Maxine Audio Effects SDK — GPU-accelerated, requires RTX GPU + Maxine SDK.
    Maxine,
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Backend::DeepFilter => write!(f, "deepfilter"),
            Backend::Maxine => write!(f, "maxine"),
        }
    }
}

impl std::str::FromStr for Backend {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "deepfilter" | "deepfilternet" | "df" => Ok(Backend::DeepFilter),
            "maxine" | "nvidia" | "nvafx" => Ok(Backend::Maxine),
            _ => anyhow::bail!("Invalid backend: {s}. Use 'deepfilter' or 'maxine'"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppRoute {
    Filtered,
    Direct,
}

impl std::fmt::Display for AppRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            AppRoute::Filtered => write!(f, "filtered"),
            AppRoute::Direct => write!(f, "direct"),
        }
    }
}

impl std::str::FromStr for AppRoute {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "filtered" | "filter" | "on" => Ok(AppRoute::Filtered),
            "direct" | "off" => Ok(AppRoute::Direct),
            _ => anyhow::bail!("Invalid route: {s}. Use 'filtered' or 'direct'"),
        }
    }
}

/// PipeWire node names used by the filter chains.
/// These match the names in the PipeWire filter chain config files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeNames {
    /// The capture node of the input (mic) filter chain
    pub input_capture: String,
    /// The capture node of the output (speaker) filter chain (the virtual sink)
    pub output_sink: String,
    /// The playback node of the output filter chain (connects to real hardware)
    #[serde(default = "default_output_playback")]
    pub output_playback: String,
}

fn default_output_playback() -> String {
    "broadcast_filter_output".into()
}

impl NodeNames {
    pub fn for_backend(backend: Backend) -> Self {
        match backend {
            Backend::DeepFilter => Self {
                input_capture: "capture.deepfilter_mic".into(),
                output_sink: "broadcast_filter_sink".into(),
                output_playback: "broadcast_filter_output".into(),
            },
            Backend::Maxine => Self {
                input_capture: "capture.maxine_mic".into(),
                output_sink: "broadcast_maxine_sink".into(),
                output_playback: "broadcast_maxine_output".into(),
            },
        }
    }

    pub fn filtered_source_name(&self) -> &str {
        self.input_capture
            .strip_prefix("capture.")
            .unwrap_or(&self.input_capture)
    }

    fn is_empty(&self) -> bool {
        self.input_capture.is_empty()
            || self.output_sink.is_empty()
            || self.output_playback.is_empty()
    }
}

impl Default for NodeNames {
    fn default() -> Self {
        Self::for_backend(Backend::DeepFilter)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BroadcastState {
    /// Global enable/disable for all filtering.
    /// Alias "master" for backward-compat with older state files.
    #[serde(alias = "master")]
    pub active: bool,
    pub default_route: AppRoute,
    #[serde(default)]
    pub app_routes: HashMap<String, AppRoute>,
    #[serde(default)]
    pub nodes: NodeNames,
    /// Which noise suppression backend to use.
    #[serde(default)]
    pub backend: Backend,
    /// Noise suppression intensity for the Maxine backend (0.0 = off, 1.0 = maximum).
    /// Stored as a value in [0.0, 1.0]; defaults to 1.0.
    #[serde(default = "default_maxine_intensity")]
    pub maxine_intensity: f32,
    /// Maxine runs dereverb_denoiser (noise and room echo) when true, the
    /// plain denoiser when false. What that costs depends on the GPU: with
    /// both chains, 2.5 GB vs 1.4 GB on an RTX 5080 (SM 120), but 1.1 GB vs
    /// 1.3 GB on an RTX 4070 Laptop (SM 89), where dereverb is the smaller.
    #[serde(default = "default_true")]
    pub maxine_dereverb: bool,
    /// Preferred output sink node.name (None = auto-detect first hardware sink)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_output_sink: Option<String>,
    /// Preferred input source node.name (None = auto-detect)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_input_source: Option<String>,
}

impl Default for BroadcastState {
    fn default() -> Self {
        Self {
            active: true,
            default_route: AppRoute::Direct,
            app_routes: HashMap::new(),
            nodes: NodeNames::default(),
            backend: Backend::default(),
            maxine_intensity: default_maxine_intensity(),
            maxine_dereverb: true,
            preferred_output_sink: None,
            preferred_input_source: None,
        }
    }
}

impl BroadcastState {
    fn state_path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        PathBuf::from(home).join(STATE_DIR).join(STATE_FILE)
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&Self::state_path())
    }

    pub fn load_from(path: &PathBuf) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let data = fs::read_to_string(path).context("Failed to read state file")?;
        let mut state: Self = serde_json::from_str(&data).context("Failed to parse state file")?;
        state.sanitize();
        Ok(state)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::state_path())
    }

    pub fn save_to(&self, path: &PathBuf) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("Failed to create state directory")?;
        }
        let data = serde_json::to_string_pretty(self)?;
        // Write a sibling temp file and rename it over the real one, so a
        // crash or a concurrent reader never sees a half-written file (which
        // would fail to parse and break every command until fixed by hand).
        let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
        tmp_name.push(format!(".tmp.{}", std::process::id()));
        let tmp = path.with_file_name(tmp_name);
        fs::write(&tmp, data).context("Failed to write state file")?;
        fs::rename(&tmp, path)
            .inspect_err(|_| {
                let _ = fs::remove_file(&tmp);
            })
            .context("Failed to replace state file")?;
        Ok(())
    }

    /// Get the route for a specific app, falling back to default.
    pub fn route_for(&self, app_binary: &str) -> AppRoute {
        let key = crate::pipewire::normalize_binary(app_binary);
        self.app_routes
            .get(&key)
            .copied()
            .unwrap_or(self.default_route)
    }

    /// Set the route for a specific app.
    pub fn set_app_route(&mut self, app_binary: &str, route: AppRoute) {
        self.app_routes
            .insert(crate::pipewire::normalize_binary(app_binary), route);
    }

    /// Set the preferred output sink (None to auto-detect).
    pub fn set_preferred_output_sink(&mut self, sink_name: Option<String>) {
        self.preferred_output_sink = sink_name;
    }

    /// Set the preferred input source (None to auto-detect).
    pub fn set_preferred_input_source(&mut self, source_name: Option<String>) {
        self.preferred_input_source = source_name;
    }

    pub fn set_backend(&mut self, backend: Backend) {
        self.backend = backend;
        self.nodes = NodeNames::for_backend(backend);
    }

    pub fn filtered_source_name(&self) -> &str {
        self.nodes.filtered_source_name()
    }

    fn sync_backend_nodes(&mut self) {
        let deepfilter_nodes = NodeNames::for_backend(Backend::DeepFilter);
        let maxine_nodes = NodeNames::for_backend(Backend::Maxine);

        if self.nodes.is_empty() {
            self.nodes = NodeNames::for_backend(self.backend);
            return;
        }

        match self.backend {
            Backend::DeepFilter if self.nodes == maxine_nodes => {
                self.nodes = deepfilter_nodes;
            }
            Backend::Maxine if self.nodes == deepfilter_nodes => {
                self.nodes = maxine_nodes;
            }
            _ => {}
        }
    }

    /// Remove stale or malformed entries from app_routes:
    /// - empty keys (serialisation artefacts)
    /// - keys ending with " (deleted)" (from old GUI versions)
    ///
    /// Also clamps maxine_intensity to [0.0, 1.0].
    pub fn sanitize(&mut self) {
        self.app_routes
            .retain(|k, _| !k.is_empty() && !k.contains("(deleted)"));
        self.maxine_intensity = self.maxine_intensity.clamp(0.0, 1.0);
        self.sync_backend_nodes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── AppRoute::FromStr ──────────────────────────────────────────────

    #[test]
    fn test_app_route_from_str_filtered() {
        for s in &["filtered", "filter", "on"] {
            assert_eq!(s.parse::<AppRoute>().unwrap(), AppRoute::Filtered);
        }
    }

    #[test]
    fn test_app_route_from_str_direct() {
        for s in &["direct", "off"] {
            assert_eq!(s.parse::<AppRoute>().unwrap(), AppRoute::Direct);
        }
    }

    #[test]
    fn test_app_route_from_str_case_insensitive() {
        assert_eq!("FILTERED".parse::<AppRoute>().unwrap(), AppRoute::Filtered);
        assert_eq!("Direct".parse::<AppRoute>().unwrap(), AppRoute::Direct);
        assert_eq!("ON".parse::<AppRoute>().unwrap(), AppRoute::Filtered);
        assert_eq!("OFF".parse::<AppRoute>().unwrap(), AppRoute::Direct);
    }

    #[test]
    fn test_app_route_from_str_invalid() {
        assert!("invalid".parse::<AppRoute>().is_err());
        assert!("".parse::<AppRoute>().is_err());
        assert!("yes".parse::<AppRoute>().is_err());
    }

    // ── AppRoute::Display ──────────────────────────────────────────────

    #[test]
    fn test_app_route_display() {
        assert_eq!(AppRoute::Filtered.to_string(), "filtered");
        assert_eq!(AppRoute::Direct.to_string(), "direct");
    }

    // ── Defaults ───────────────────────────────────────────────────────

    #[test]
    fn test_default_state() {
        let s = BroadcastState::default();
        assert!(s.active);
        assert_eq!(s.default_route, AppRoute::Direct);
        assert!(s.app_routes.is_empty());
    }

    #[test]
    fn test_node_names_default() {
        let n = NodeNames::default();
        assert_eq!(n.input_capture, "capture.deepfilter_mic");
        assert_eq!(n.output_sink, "broadcast_filter_sink");
        assert_eq!(n.output_playback, "broadcast_filter_output");
    }

    #[test]
    fn test_node_names_for_maxine_backend() {
        let n = NodeNames::for_backend(Backend::Maxine);
        assert_eq!(n.input_capture, "capture.maxine_mic");
        assert_eq!(n.output_sink, "broadcast_maxine_sink");
        assert_eq!(n.output_playback, "broadcast_maxine_output");
        assert_eq!(n.filtered_source_name(), "maxine_mic");
    }

    // ── route_for / set_app_route ──────────────────────────────────────

    #[test]
    fn test_route_for_known_app() {
        let mut s = BroadcastState::default();
        s.set_app_route("brave", AppRoute::Filtered);
        assert_eq!(s.route_for("brave"), AppRoute::Filtered);
    }

    #[test]
    fn test_route_for_unknown_app() {
        let s = BroadcastState::default(); // default_route = Direct
        assert_eq!(s.route_for("unknown_app"), AppRoute::Direct);
    }

    #[test]
    fn test_route_for_case_insensitive() {
        let mut s = BroadcastState::default();
        s.set_app_route("brave", AppRoute::Filtered);
        // Lookup with different case should still match (key lowered on set and get)
        assert_eq!(s.route_for("Brave"), AppRoute::Filtered);
        assert_eq!(s.route_for("BRAVE"), AppRoute::Filtered);
    }

    #[test]
    fn test_set_app_route_strips_deleted_suffix_from_key() {
        // The panel's per-app toggle sends the binary verbatim from apps
        // --json ("brave (deleted)" right after Brave replaced its binary
        // on disk), and cmd_route persists the preference through
        // set_app_route with that raw string. The key must be normalised
        // down to plain "brave", or apply_routes misses it and the saved
        // preference silently stops working across relaunches.
        let mut s = BroadcastState::default();
        s.set_app_route("brave (deleted)", AppRoute::Direct);
        assert_eq!(s.route_for("brave"), AppRoute::Direct);
        // Lookup side normalises too
        assert_eq!(s.route_for("brave (deleted)"), AppRoute::Direct);
        // And no "(deleted)" key ever persisted
        assert!(!s.app_routes.contains_key("brave (deleted)"));
    }

    #[test]
    fn test_set_app_route() {
        let mut s = BroadcastState::default();
        s.set_app_route("spotify", AppRoute::Direct);
        assert_eq!(s.route_for("spotify"), AppRoute::Direct);
        // Overwrite
        s.set_app_route("spotify", AppRoute::Filtered);
        assert_eq!(s.route_for("spotify"), AppRoute::Filtered);
    }

    // ── Serde ──────────────────────────────────────────────────────────

    #[test]
    fn test_serde_roundtrip() {
        let mut s = BroadcastState {
            active: false,
            ..Default::default()
        };
        s.set_app_route("brave", AppRoute::Filtered);

        let json = serde_json::to_string(&s).unwrap();
        let s2: BroadcastState = serde_json::from_str(&json).unwrap();

        assert!(!s2.active);
        assert_eq!(s2.route_for("brave"), AppRoute::Filtered);
        assert_eq!(s2.nodes.input_capture, s.nodes.input_capture);
    }

    #[test]
    fn test_serde_roundtrip_with_preferred_devices() {
        let mut s = BroadcastState::default();
        s.set_preferred_output_sink(Some("alsa_output.pci-0000_0c_00.4.analog-stereo".into()));
        s.set_preferred_input_source(Some("alsa_input.pci-0000_0c_00.4.analog-stereo".into()));

        let json = serde_json::to_string(&s).unwrap();
        let s2: BroadcastState = serde_json::from_str(&json).unwrap();

        assert_eq!(
            s2.preferred_output_sink.as_deref(),
            Some("alsa_output.pci-0000_0c_00.4.analog-stereo")
        );
        assert_eq!(
            s2.preferred_input_source.as_deref(),
            Some("alsa_input.pci-0000_0c_00.4.analog-stereo")
        );
    }

    #[test]
    fn test_serde_missing_optional_fields() {
        // Minimal JSON without nodes, app_routes, or preferred devices — serde defaults should kick in
        let json = r#"{"active":true,"default_route":"filtered"}"#;
        let s: BroadcastState = serde_json::from_str(json).unwrap();
        assert!(s.app_routes.is_empty());
        assert_eq!(s.nodes.output_sink, "broadcast_filter_sink");
        assert_eq!(s.default_route, AppRoute::Filtered);
        assert!(s.preferred_output_sink.is_none());
        assert!(s.preferred_input_source.is_none());
    }

    #[test]
    fn test_serde_maxine_backend_syncs_legacy_default_nodes() {
        let mut s: BroadcastState = serde_json::from_str(
            r#"{"active":true,"default_route":"filtered","backend":"maxine"}"#,
        )
        .unwrap();
        s.sanitize();
        assert_eq!(s.backend, Backend::Maxine);
        assert_eq!(s.nodes.input_capture, "capture.maxine_mic");
        assert_eq!(s.nodes.output_sink, "broadcast_maxine_sink");
        assert_eq!(s.nodes.output_playback, "broadcast_maxine_output");
    }

    #[test]
    fn test_serde_backward_compat_old_state_file() {
        // Old state files used "master", "input_filter", "output_filter"
        let json = r#"{"master":false,"input_filter":true,"output_filter":false,"default_route":"direct"}"#;
        let s: BroadcastState = serde_json::from_str(json).unwrap();
        assert!(!s.active); // "master" alias maps to "active"
        assert_eq!(s.default_route, AppRoute::Direct);
    }

    #[test]
    fn test_preferred_devices_not_serialized_when_none() {
        let s = BroadcastState::default();
        let json = serde_json::to_string_pretty(&s).unwrap();
        assert!(!json.contains("preferred_output_sink"));
        assert!(!json.contains("preferred_input_source"));
    }

    // ── Backend ────────────────────────────────────────────────────────

    #[test]
    fn test_backend_default_is_deepfilter() {
        assert_eq!(BroadcastState::default().backend, Backend::DeepFilter);
    }

    #[test]
    fn test_backend_from_str() {
        assert_eq!(
            "deepfilter".parse::<Backend>().unwrap(),
            Backend::DeepFilter
        );
        assert_eq!("maxine".parse::<Backend>().unwrap(), Backend::Maxine);
        assert_eq!("df".parse::<Backend>().unwrap(), Backend::DeepFilter);
        assert_eq!("nvidia".parse::<Backend>().unwrap(), Backend::Maxine);
        assert!("invalid".parse::<Backend>().is_err());
    }

    #[test]
    fn test_backend_display() {
        assert_eq!(Backend::DeepFilter.to_string(), "deepfilter");
        assert_eq!(Backend::Maxine.to_string(), "maxine");
    }

    #[test]
    fn test_backend_serde_roundtrip() {
        let mut s = BroadcastState::default();
        s.set_backend(Backend::Maxine);
        let json = serde_json::to_string(&s).unwrap();
        let s2: BroadcastState = serde_json::from_str(&json).unwrap();
        assert_eq!(s2.backend, Backend::Maxine);
        assert_eq!(s2.nodes.input_capture, "capture.maxine_mic");
    }

    #[test]
    fn test_set_backend_updates_nodes() {
        let mut s = BroadcastState::default();
        s.set_backend(Backend::Maxine);
        assert_eq!(s.filtered_source_name(), "maxine_mic");
        assert_eq!(s.nodes.output_sink, "broadcast_maxine_sink");

        s.set_backend(Backend::DeepFilter);
        assert_eq!(s.filtered_source_name(), "deepfilter_mic");
        assert_eq!(s.nodes.output_sink, "broadcast_filter_sink");
    }

    // ── sanitize ───────────────────────────────────────────────────────

    #[test]
    fn test_sanitize_removes_empty_keys() {
        let mut s = BroadcastState::default();
        s.app_routes.insert("".to_string(), AppRoute::Direct);
        s.app_routes.insert("brave".to_string(), AppRoute::Filtered);
        s.sanitize();
        assert!(!s.app_routes.contains_key(""));
        assert!(s.app_routes.contains_key("brave"));
    }

    #[test]
    fn test_sanitize_removes_deleted_entries() {
        let mut s = BroadcastState::default();
        s.app_routes
            .insert("brave (deleted)".to_string(), AppRoute::Filtered);
        s.app_routes.insert("spotify".to_string(), AppRoute::Direct);
        s.sanitize();
        assert!(!s.app_routes.contains_key("brave (deleted)"));
        assert!(s.app_routes.contains_key("spotify"));
    }

    #[test]
    fn test_load_sanitizes_on_load() {
        let dir = std::env::temp_dir().join(format!("broadcast_sanitize_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        // Write state with stale entries as-if from old config file
        let raw = r#"{"active":true,"default_route":"direct","app_routes":{"":"direct","brave (deleted)":"filtered","electron":"direct"}}"#;
        std::fs::write(&path, raw).unwrap();

        let state = BroadcastState::load_from(&path).unwrap();
        assert!(!state.app_routes.contains_key(""));
        assert!(!state.app_routes.contains_key("brave (deleted)"));
        assert!(state.app_routes.contains_key("electron"));

        std::fs::remove_dir_all(&dir).ok();
    }

    // ── File I/O (load / save) ─────────────────────────────────────────

    #[test]
    fn test_load_missing_file() {
        let path =
            std::env::temp_dir().join(format!("broadcast_test_{}/config.json", std::process::id()));
        let state = BroadcastState::load_from(&path).unwrap();
        assert_eq!(state.default_route, AppRoute::Direct);
    }

    #[test]
    fn test_save_and_load() {
        let dir = std::env::temp_dir().join(format!("broadcast_save_{}", std::process::id()));
        let path = dir.join("config.json");

        let mut s = BroadcastState {
            active: false,
            ..Default::default()
        };
        s.set_app_route("brave", AppRoute::Filtered);
        s.save_to(&path).unwrap();

        let loaded = BroadcastState::load_from(&path).unwrap();
        assert!(!loaded.active);
        assert_eq!(loaded.route_for("brave"), AppRoute::Filtered);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_load_corrupt_json() {
        let dir = std::env::temp_dir().join(format!("broadcast_corrupt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, "NOT JSON {{{{").unwrap();

        assert!(BroadcastState::load_from(&path).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    // ── maxine_intensity ───────────────────────────────────────────────

    #[test]
    fn test_maxine_intensity_default() {
        let s = BroadcastState::default();
        assert_eq!(s.maxine_intensity, 1.0);
    }

    #[test]
    fn test_sanitize_clamps_intensity_above_one() {
        let mut s = BroadcastState {
            maxine_intensity: 1.5,
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.maxine_intensity, 1.0);
    }

    #[test]
    fn test_sanitize_clamps_intensity_below_zero() {
        let mut s = BroadcastState {
            maxine_intensity: -0.5,
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.maxine_intensity, 0.0);
    }

    #[test]
    fn test_maxine_intensity_serde_roundtrip() {
        let s = BroadcastState {
            maxine_intensity: 0.75,
            ..Default::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        let s2: BroadcastState = serde_json::from_str(&json).unwrap();
        assert!((s2.maxine_intensity - 0.75).abs() < 1e-6);
    }

    #[test]
    fn test_maxine_intensity_defaults_to_one_when_missing() {
        let json = r#"{"active":true,"default_route":"direct"}"#;
        let s: BroadcastState = serde_json::from_str(json).unwrap();
        assert_eq!(s.maxine_intensity, 1.0);
    }

    #[test]
    fn test_maxine_dereverb_defaults_on_for_existing_state_files() {
        // State written before the option existed keeps the effect it had.
        let json = r#"{"active":true,"default_route":"direct"}"#;
        let s: BroadcastState = serde_json::from_str(json).unwrap();
        assert!(s.maxine_dereverb);
        assert!(BroadcastState::default().maxine_dereverb);
    }

    #[test]
    fn test_maxine_dereverb_round_trips() {
        let s = BroadcastState {
            maxine_dereverb: false,
            ..Default::default()
        };
        let back: BroadcastState =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(!back.maxine_dereverb);
    }

    // ── save atomicity ─────────────────────────────────────────────────

    #[test]
    fn test_save_replaces_file_and_leaves_no_temp_behind() {
        let dir = std::env::temp_dir().join(format!("broadcast_atomic_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("config.json");

        let mut s = BroadcastState::default();
        s.save_to(&path).unwrap();
        s.active = false;
        s.save_to(&path).unwrap();

        assert!(!BroadcastState::load_from(&path).unwrap().active);
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1, "temp file left behind: {entries:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    // ── StateLock ──────────────────────────────────────────────────────

    #[test]
    fn test_state_lock_is_exclusive_until_dropped() {
        let dir = std::env::temp_dir().join(format!("broadcast_lock_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("lock");

        let held = StateLock::acquire_at(&path).unwrap();
        // flock is per open file description, so a second open in this
        // same process contends exactly like another process would.
        let other = fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(other.try_lock().is_err(), "lock should be held");

        drop(held);
        assert!(other.try_lock().is_ok(), "lock should be released on drop");
        let _ = fs::remove_dir_all(&dir);
    }
}
