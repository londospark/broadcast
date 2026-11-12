use anyhow::Result;
use clap::{Parser, Subcommand};

use broadcast_core::backend::{PipeWireBackend, RealBackend};
use broadcast_core::state::{Backend, NodeNames};
use broadcast_core::{filter, routing, state::BroadcastState};

#[derive(Parser)]
#[command(
    name = "broadcast-ctl",
    about = "AI noise suppression control for PipeWire",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Toggle noise suppression on/off
    Toggle,
    /// Enable noise suppression
    On,
    /// Disable noise suppression (passthrough)
    Off,
    /// Show current status
    Status {
        /// Output format for Ironbar widget
        #[arg(long)]
        ironbar: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Route an app through filtered or direct output
    Route {
        /// App name (matched against binary name)
        app: String,
        /// Route mode: filtered or direct
        mode: String,
    },
    /// Route a single audio stream by id, independently of other streams
    /// from the same app (see 'apps --json' for ids). Useful for apps like
    /// browsers that run every window/tab through one shared audio process
    /// PipeWire can't otherwise tell apart. Not persisted — 'apply' falls
    /// back to the app-level default the next time it runs.
    RouteId {
        /// Stream id, from 'broadcast-ctl apps' or 'apps --json'
        id: u32,
        /// Route mode: filtered or direct
        mode: String,
    },
    /// List running audio apps and their routing
    Apps {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Apply saved routing preferences to all running streams,
    /// and ensure the default source is the clean mic
    Apply,
    /// List available audio devices
    Devices {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Set preferred audio device
    SetDevice {
        /// Device type: "output" (sink/speakers) or "input" (source/mic)
        device_type: String,
        /// Device node name (use 'devices' command to see available names), or "auto" to clear
        device_name: String,
    },
    /// Check filter health and repair routing issues
    FixRouting,
    /// Install a systemd user service to auto-apply routes at login
    InstallService,
    /// Set the noise suppression backend (deepfilter or maxine)
    SetBackend {
        /// Backend name: "deepfilter" (CPU, any GPU) or "maxine" (NVIDIA RTX, requires SDK)
        backend: String,
    },
    /// Generate PipeWire filter chain config files for the active backend
    InstallConfig {
        /// Actually restart PipeWire after writing config (default: just write files)
        #[arg(long)]
        apply: bool,
    },
    /// Set the Maxine backend denoising intensity (0-100)
    SetIntensity {
        /// Intensity percentage, 0 (off) to 100 (maximum)
        percent: f32,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let backend = RealBackend;

    match cli.command {
        Commands::Toggle => cmd_toggle(&backend)?,
        Commands::On => cmd_set(&backend, true)?,
        Commands::Off => cmd_set(&backend, false)?,
        Commands::Status { ironbar, json } => cmd_status(&backend, ironbar, json)?,
        Commands::Route { app, mode } => cmd_route(&backend, &app, &mode)?,
        Commands::RouteId { id, mode } => cmd_route_id(&backend, id, &mode)?,
        Commands::Apps { json } => cmd_apps(&backend, json)?,
        Commands::Apply => cmd_apply(&backend)?,
        Commands::Devices { json } => cmd_devices(&backend, json)?,
        Commands::SetDevice {
            device_type,
            device_name,
        } => cmd_set_device(&backend, &device_type, &device_name)?,
        Commands::FixRouting => cmd_fix_routing(&backend)?,
        Commands::InstallService => cmd_install_service()?,
        Commands::SetBackend { backend: name } => cmd_set_backend(&backend, &name)?,
        Commands::InstallConfig { apply } => cmd_install_config(apply)?,
        Commands::SetIntensity { percent } => cmd_set_intensity(percent)?,
    }
    Ok(())
}

fn cmd_toggle(backend: &dyn PipeWireBackend) -> Result<()> {
    let mut state = BroadcastState::load()?;
    if !filter::filters_loaded(backend, &state).unwrap_or(false) {
        eprintln!("⚠  Filter chains not loaded — run 'broadcast-ctl install-config --apply' first");
    }
    let active = !state.active;
    state.active = active;

    filter::set_filter_active(backend, &state, active)?;

    if active {
        routing::apply_routes(backend, &state)?;
        ensure_default_source(backend, &state);
    } else {
        routing::bypass_all(backend, &state)?;
    }

    state.save()?;

    let icon = if active { "󰍬" } else { "󰍭" };
    let label = if active { "ON" } else { "OFF" };
    eprintln!("{icon} Broadcast {label}");
    Ok(())
}

fn cmd_set(backend: &dyn PipeWireBackend, active: bool) -> Result<()> {
    let mut state = BroadcastState::load()?;
    if active && !filter::filters_loaded(backend, &state).unwrap_or(false) {
        eprintln!("⚠  Filter chains not loaded — run 'broadcast-ctl install-config --apply' first");
    }
    state.active = active;

    filter::set_filter_active(backend, &state, active)?;

    if active {
        routing::apply_routes(backend, &state)?;
        ensure_default_source(backend, &state);
    } else {
        routing::bypass_all(backend, &state)?;
    }

    state.save()?;

    let icon = if active { "󰍬" } else { "󰍭" };
    let label = if active { "ON" } else { "OFF" };
    eprintln!("{icon} Broadcast {label}");
    Ok(())
}

fn cmd_status(backend: &dyn PipeWireBackend, ironbar: bool, json: bool) -> Result<()> {
    let state = BroadcastState::load()?;
    let health = filter::filter_health(backend, &state);

    if json {
        let status = serde_json::json!({
            "active": state.active,
            "backend": state.backend.to_string(),
            "filters_loaded": health.filters_loaded,
            "input_running": health.input_running,
            "output_running": health.output_running,
            "default_source_correct": health.default_source_correct,
            "input_muted": health.input_muted,
            "muted_inputs": health.muted_inputs,
            "health": if health.is_ok() { "ok" } else { "degraded" },
            "issues": health.issues,
            "default_route": state.default_route,
            "maxine_intensity": state.maxine_intensity,
            "maxine_available": broadcast_core::is_maxine_available(),
            "app_routes": state.app_routes,
            "preferred_output_sink": state.preferred_output_sink,
            "preferred_input_source": state.preferred_input_source,
        });
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else if ironbar {
        // Ironbar label: icon + text. Color classes not supported inline so we use icon state.
        if state.active && health.filters_loaded && health.is_ok() {
            println!("󰍬 Broadcast");
        } else if state.active && health.filters_loaded {
            // Running but degraded (wrong default source, etc.)
            println!("󰍬 !");
        } else if health.filters_loaded {
            println!("󰍭");
        } else {
            // Filters not loaded at all
            println!("󰍮");
        }
    } else {
        let status = if state.active { "ON" } else { "OFF" };
        let filter_status = if health.filters_loaded {
            "loaded"
        } else {
            "not loaded"
        };
        let health_str = if health.is_ok() { "OK" } else { "degraded" };
        println!("Broadcast: {status}");
        println!("Backend:   {}", state.backend);
        println!("Filters:   {filter_status}");
        println!("Health:    {health_str}");
        println!(
            "Input muted: {}",
            if health.input_muted {
                format!("yes ({})", health.muted_inputs.join(", "))
            } else {
                "no".to_string()
            }
        );
        println!("Default route: {}", state.default_route);
        println!(
            "Output device: {}",
            state.preferred_output_sink.as_deref().unwrap_or("(auto)")
        );
        println!(
            "Input device:  {}",
            state.preferred_input_source.as_deref().unwrap_or("(auto)")
        );
        if !health.issues.is_empty() {
            println!();
            println!("Issues:");
            for issue in &health.issues {
                println!("  ⚠  {issue}");
            }
        }
        if !state.app_routes.is_empty() {
            println!();
            println!("App routes:");
            for (app, route) in &state.app_routes {
                println!("  {app}: {route}");
            }
        }
    }
    Ok(())
}

fn cmd_route(backend: &dyn PipeWireBackend, app: &str, mode: &str) -> Result<()> {
    let route: broadcast_core::state::AppRoute = mode.parse()?;
    let mut state = BroadcastState::load()?;

    if state.active {
        let moved = routing::route_app(backend, &state, app, route)?;
        eprintln!("Routed {moved} stream(s) for '{app}' → {route}");
    }

    // Save preference
    state.set_app_route(app, route);
    state.save()?;
    Ok(())
}

fn cmd_route_id(backend: &dyn PipeWireBackend, id: u32, mode: &str) -> Result<()> {
    let route: broadcast_core::state::AppRoute = mode.parse()?;
    let state = BroadcastState::load()?;

    if !state.active {
        eprintln!("Broadcast is OFF — not routing");
        return Ok(());
    }

    routing::route_stream_id(backend, &state, id, route)?;
    eprintln!("Routed stream {id} → {route}");
    Ok(())
}

fn cmd_apps(backend: &dyn PipeWireBackend, json: bool) -> Result<()> {
    let state = BroadcastState::load()?;
    let apps = routing::list_apps(backend, &state)?;

    if json {
        let out: Vec<serde_json::Value> = apps
            .iter()
            .map(|app| {
                serde_json::json!({
                    "id": app.id,
                    "name": if !app.name.is_empty() { &app.name } else { &app.binary },
                    "binary": app.binary,
                    "media": app.media,
                    "route": app.route,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if apps.is_empty() {
        println!("No audio streams playing.");
        return Ok(());
    }
    for app in &apps {
        let icon = match app.route {
            broadcast_core::state::AppRoute::Filtered => "■",
            broadcast_core::state::AppRoute::Direct => "○",
        };
        let name = if !app.name.is_empty() {
            &app.name
        } else {
            &app.binary
        };
        println!("  {icon} {name} ({}) → {}", app.binary, app.route);
    }
    Ok(())
}

fn cmd_apply(backend: &dyn PipeWireBackend) -> Result<()> {
    let state = BroadcastState::load()?;
    if !state.active {
        eprintln!("Broadcast is OFF — not applying routes");
        return Ok(());
    }
    routing::apply_routes(backend, &state)?;
    ensure_default_source(backend, &state);
    eprintln!("Applied saved routing preferences");
    Ok(())
}

fn cmd_devices(backend: &dyn PipeWireBackend, json: bool) -> Result<()> {
    let state = BroadcastState::load()?;

    let output_devices = broadcast_core::list_output_devices(backend, &state.nodes.output_sink)?;
    let input_devices = broadcast_core::list_input_devices(backend)?;

    if json {
        let out = serde_json::json!({
            "output": output_devices,
            "input": input_devices,
            "preferred_output_sink": state.preferred_output_sink,
            "preferred_input_source": state.preferred_input_source,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!("Output devices (sinks):");
    if output_devices.is_empty() {
        println!("  (none found)");
    } else {
        for dev in &output_devices {
            let marker = if state.preferred_output_sink.as_deref() == Some(&dev.name) {
                " ◉"
            } else {
                "  "
            };
            println!("{marker} {}", dev.description);
            println!("    name: {}", dev.name);
        }
    }

    println!();
    println!("Input devices (sources):");
    if input_devices.is_empty() {
        println!("  (none found)");
    } else {
        for dev in &input_devices {
            let marker = if state.preferred_input_source.as_deref() == Some(&dev.name) {
                " ◉"
            } else {
                "  "
            };
            println!("{marker} {}", dev.description);
            println!("    name: {}", dev.name);
        }
    }

    if state.preferred_output_sink.is_none() && state.preferred_input_source.is_none() {
        println!();
        println!("No preferred devices set (using auto-detect).");
        println!("Use: broadcast-ctl set-device output <name>");
        println!("     broadcast-ctl set-device input <name>");
    }

    Ok(())
}

fn cmd_set_device(
    backend: &dyn PipeWireBackend,
    device_type: &str,
    device_name: &str,
) -> Result<()> {
    let mut state = BroadcastState::load()?;

    match device_type.to_lowercase().as_str() {
        "output" | "sink" | "out" => {
            if device_name == "auto" || device_name == "none" {
                state.set_preferred_output_sink(None);
                eprintln!("Output device set to auto-detect");
            } else {
                // Validate the device exists
                let devices =
                    broadcast_core::list_output_devices(backend, &state.nodes.output_sink)?;
                let found = devices.iter().any(|d| d.name == device_name);
                if !found {
                    anyhow::bail!(
                        "Output device '{}' not found. Run 'broadcast-ctl devices' to see available devices.",
                        device_name
                    );
                }
                state.set_preferred_output_sink(Some(device_name.to_string()));
                let desc = devices
                    .iter()
                    .find(|d| d.name == device_name)
                    .map(|d| d.description.as_str())
                    .unwrap_or(device_name);
                eprintln!("Output device set to: {desc}");
            }
        }
        "input" | "source" | "in" => {
            if device_name == "auto" || device_name == "none" {
                state.set_preferred_input_source(None);
                eprintln!("Input device set to auto-detect");
            } else {
                let devices = broadcast_core::list_input_devices(backend)?;
                let found = devices.iter().any(|d| d.name == device_name);
                if !found {
                    anyhow::bail!(
                        "Input device '{}' not found. Run 'broadcast-ctl devices' to see available devices.",
                        device_name
                    );
                }
                state.set_preferred_input_source(Some(device_name.to_string()));
                let desc = devices
                    .iter()
                    .find(|d| d.name == device_name)
                    .map(|d| d.description.as_str())
                    .unwrap_or(device_name);
                eprintln!("Input device set to: {desc}");
            }
        }
        _ => {
            anyhow::bail!(
                "Invalid device type '{}'. Use 'output' or 'input'.",
                device_type
            );
        }
    }

    state.save()?;

    if state.active {
        routing::apply_routes(backend, &state)?;
        eprintln!("Routes re-applied with new device");
    }

    Ok(())
}

// ── Helpers ────────────────────────────────────────────────────────────────

/// Set the default PulseAudio/PipeWire source to the clean mic node.
/// Derives the playback node name from the capture node name (strips "capture." prefix).
fn ensure_default_source(backend: &dyn PipeWireBackend, state: &BroadcastState) {
    let source_name = state.filtered_source_name();
    if let Err(e) = backend.set_default_source(source_name) {
        eprintln!("⚠  Could not set default source to '{source_name}': {e}");
    }
    if let Err(e) = write_wireplumber_default_source(source_name) {
        eprintln!("⚠  Could not persist default source policy for '{source_name}': {e}");
    }
}

fn write_wireplumber_default_source(source_name: &str) -> Result<()> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let conf_dir = std::path::PathBuf::from(&home).join(".config/wireplumber/wireplumber.conf.d");
    std::fs::create_dir_all(&conf_dir)?;
    let conf_path = conf_dir.join("50-broadcast-defaults.conf");
    let content = format!(
        r#"# Broadcast defaults: hard-pin the filtered mic as the default audio source.
# WirePlumber 0.5 supports setting defaults via wireplumber.settings.
wireplumber.settings = {{
  default.audio.source = "{source_name}"
}}
"#
    );
    std::fs::write(&conf_path, content)?;
    Ok(())
}

// ── New commands ───────────────────────────────────────────────────────────

/// Diagnose and repair the audio routing.
fn cmd_fix_routing(backend: &dyn PipeWireBackend) -> Result<()> {
    let state = BroadcastState::load()?;
    let health = filter::filter_health(backend, &state);

    println!("=== Broadcast Routing Diagnostics ===");
    println!(
        "Filters loaded:        {}",
        if health.filters_loaded { "✓" } else { "✗" }
    );
    println!(
        "Input filter running:  {}",
        if health.input_running { "✓" } else { "✗" }
    );
    println!(
        "Output filter running: {}",
        if health.output_running { "✓" } else { "✗" }
    );
    println!(
        "Default source correct:{}",
        if health.default_source_correct {
            " ✓"
        } else {
            " ✗"
        }
    );
    println!(
        "Hardware input muted:  {}",
        if health.input_muted { " ✗" } else { " ✓" }
    );

    if health.is_ok() {
        println!("\n✓ Everything looks healthy.");
        return Ok(());
    }

    println!("\nIssues found:");
    for issue in &health.issues {
        println!("  ⚠  {issue}");
    }
    println!("\nAttempting repairs...");

    if !health.default_source_correct {
        let source_name = state.filtered_source_name();
        match backend.set_default_source(source_name) {
            Ok(()) => {
                println!("  ✓ Default source set to '{source_name}'");
                if let Err(e) = write_wireplumber_default_source(source_name) {
                    println!("  ⚠ Failed to persist default source policy: {e}");
                }
            }
            Err(e) => println!("  ✗ Failed to set default source: {e}"),
        }
    }

    if health.input_muted {
        for source in &health.muted_inputs {
            match backend.set_source_mute(source, false) {
                Ok(()) => println!("  ✓ Unmuted hardware input '{source}'"),
                Err(e) => println!("  ✗ Failed to unmute '{source}': {e}"),
            }
        }
    }

    if state.active && health.filters_loaded {
        match routing::apply_routes(backend, &state) {
            Ok(()) => println!("  ✓ Routes re-applied"),
            Err(e) => println!("  ✗ Failed to apply routes: {e}"),
        }
    }

    if !health.filters_loaded {
        println!("  ! Filter chains missing — run: broadcast-ctl install-config --apply");
    }

    Ok(())
}

/// Generate and enable a systemd user service for broadcast.
fn cmd_install_service() -> Result<()> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let service_dir = std::path::PathBuf::from(&home).join(".config/systemd/user");
    std::fs::create_dir_all(&service_dir)?;

    let binary = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| format!("{home}/.local/bin/broadcast-ctl"));

    let service = format!(
        r#"[Unit]
Description=Broadcast Noise Suppression Router
Documentation=https://github.com/yourusername/broadcast
After=pipewire.service wireplumber.service
Wants=pipewire.service wireplumber.service

[Service]
Type=oneshot
RemainAfterExit=yes
# Wait for WirePlumber to finish setting up audio devices
ExecStartPre=/bin/sleep 3
ExecStart={binary} apply
ExecStop={binary} off

[Install]
WantedBy=default.target
"#,
        binary = binary
    );

    let service_path = service_dir.join("broadcast.service");
    std::fs::write(&service_path, &service)?;
    println!("Wrote {}", service_path.display());

    // Enable it
    let status = std::process::Command::new("systemctl")
        .args(["--user", "enable", "broadcast.service"])
        .status()?;
    if status.success() {
        println!("✓ broadcast.service enabled for autostart at login");
        println!("  Start it now with: systemctl --user start broadcast.service");
    } else {
        eprintln!("⚠  systemctl enable failed — you may need to enable it manually");
    }

    Ok(())
}

/// Switch the noise suppression backend and regenerate PipeWire configs.
fn cmd_set_backend(backend: &dyn PipeWireBackend, name: &str) -> Result<()> {
    let new_backend: Backend = name.parse()?;
    let mut state = BroadcastState::load()?;
    state.set_backend(new_backend);
    state.save()?;
    write_wireplumber_default_source(state.filtered_source_name())?;
    eprintln!("Backend set to: {new_backend}");
    eprintln!(
        "Run 'broadcast-ctl install-config --apply' to reload PipeWire with the new backend."
    );
    if state.active {
        let _ = filter::set_filter_active(backend, &state, true);
    }
    Ok(())
}

/// Set the Maxine denoising intensity and, if the Maxine backend is active
/// and its config is already installed, rewrite the filter chain config with
/// the new value in place (a PipeWire restart is still needed to apply it,
/// same as any other `install-config` change).
fn cmd_set_intensity(percent: f32) -> Result<()> {
    let mut state = BroadcastState::load()?;
    state.maxine_intensity = (percent / 100.0).clamp(0.0, 1.0);
    state.save()?;
    eprintln!(
        "Maxine intensity set to {:.0}%",
        state.maxine_intensity * 100.0
    );

    if state.backend == Backend::Maxine {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let conf_dir = std::path::PathBuf::from(&home).join(".config/pipewire/pipewire.conf.d");
        if conf_dir.exists() {
            write_maxine_configs(&conf_dir, state.maxine_intensity)?;
            eprintln!(
                "Config rewritten. Run 'broadcast-ctl install-config --apply' to reload PipeWire."
            );
        }
    }
    Ok(())
}

/// Write PipeWire filter chain config files for the active backend.
/// With --apply also restarts pipewire to reload the filter chain.
fn cmd_install_config(apply: bool) -> Result<()> {
    let state = BroadcastState::load()?;
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let conf_dir = std::path::PathBuf::from(&home).join(".config/pipewire/pipewire.conf.d");
    std::fs::create_dir_all(&conf_dir)?;

    match state.backend {
        Backend::DeepFilter => write_deepfilter_configs(&conf_dir)?,
        Backend::Maxine => write_maxine_configs(&conf_dir, state.maxine_intensity)?,
    }

    write_wireplumber_default_source(state.filtered_source_name())?;

    println!("✓ Filter chain configs written to {}", conf_dir.display());

    if apply {
        eprintln!("Restarting PipeWire...");
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        let status = std::process::Command::new("systemctl")
            .args([
                "--user",
                "restart",
                "pipewire.service",
                "pipewire-pulse.service",
                "wireplumber.service",
            ])
            .status()?;
        if status.success() {
            println!("✓ PipeWire restarted");
            // Give it a moment to load
            std::thread::sleep(std::time::Duration::from_secs(2));
            println!("  Filters should now be available. Run: broadcast-ctl status");
        } else {
            eprintln!("⚠  PipeWire restart failed — try: systemctl --user restart pipewire");
        }
    } else {
        println!("  Restart PipeWire to apply: broadcast-ctl install-config --apply");
    }

    Ok(())
}

/// PipeWire output loopback config: creates `broadcast_filter_sink` as a
/// virtual sink that passes audio through to real hardware without any
/// processing.  We deliberately do NOT apply a denoiser here — voice
/// denoisers treat music/game audio as noise and effectively mute it.
/// Denoising is done only on the microphone (input) side.
const OUTPUT_LOOPBACK_CONF: &str = r#"context.modules = [
  {
    name = libpipewire-module-loopback
    flags = [ nofail ]
    args = {
      node.description = "Broadcast Filter"
      capture.props = {
        node.name    = "broadcast_filter_sink"
        media.class  = Audio/Sink
        audio.rate   = 48000
      }
      playback.props = {
        node.name    = "broadcast_filter_output"
        node.passive = true
        audio.rate   = 48000
      }
    }
  }
]
"#;

fn write_deepfilter_configs(conf_dir: &std::path::Path) -> Result<()> {
    let input_conf = r#"context.modules = [
  {
    name = libpipewire-module-filter-chain
    flags = [ nofail ]
    args = {
      node.description = "Clean Mic (DeepFilter)"
      media.name        = "Clean Mic"
      filter.graph = {
        nodes = [
          {
            type   = ladspa
            name   = deepfilter
            plugin = "libdeep_filter_ladspa"
            label  = deep_filter_mono
            control = {
              "Attenuation Limit (dB)" = 100
            }
          }
        ]
      }
      capture.props = {
        node.name    = "capture.deepfilter_mic"
        node.passive = true
        audio.rate   = 48000
      }
      playback.props = {
        node.name    = "deepfilter_mic"
        media.class  = Audio/Source
        audio.rate   = 48000
      }
    }
  }
]
"#;

    let output_conf = OUTPUT_LOOPBACK_CONF;

    std::fs::write(conf_dir.join("50-deepfilter-input.conf"), input_conf)?;
    std::fs::write(conf_dir.join("50-deepfilter-output.conf"), output_conf)?;
    // Remove any Maxine configs to avoid conflicts
    let _ = std::fs::remove_file(conf_dir.join("50-maxine-input.conf"));
    let _ = std::fs::remove_file(conf_dir.join("50-maxine-output.conf"));
    println!("  Wrote DeepFilterNet config (CPU-based noise suppression)");
    Ok(())
}

fn write_maxine_systemd_env(conf_dir: &std::path::Path) -> Result<()> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let user_systemd_dir = std::path::PathBuf::from(&home).join(".config/systemd/user");
    let dropin_dir = user_systemd_dir.join("pipewire.service.d");
    let script_path = user_systemd_dir.join("generate_maxine_env.sh");
    let dropin_path = dropin_dir.join("maxine-env.conf");

    std::fs::create_dir_all(&dropin_dir)?;

    let script = r#"#!/bin/sh
set -eu

SDK_DIR="${NVAFX_SDK:-$HOME/.local/share/nvidia-maxine-sdk/current}"
ENV_FILE="$HOME/.config/systemd/user/pipewire-maxine.env"

# Auto-detect this GPU's architecture so the plugin picks the matching
# sm_<N>/ model directory out of a runtime bundle covering several
# architectures (see install-maxine-runtime.sh), instead of whichever one
# a plain directory scan happens to find first. A manually-set NVAFX_SM
# in the environment always wins.
SM_VALUE="${NVAFX_SM:-}"
if [ -z "$SM_VALUE" ] && command -v nvidia-smi >/dev/null 2>&1; then
  SM_VALUE="$(nvidia-smi --query-gpu=compute_cap --format=csv,noheader 2>/dev/null | head -1 | tr -d '.' || true)"
fi

append_path() {
  current="$1"
  value="$2"

  if [ -z "$current" ]; then
    printf '%s' "$value"
  else
    printf '%s:%s' "$current" "$value"
  fi
}

LADSPA_PATH_VALUE=""
for dir in "$HOME/.local/lib/ladspa" /usr/lib/ladspa /usr/lib64/ladspa /usr/lib; do
  if [ -d "$dir" ]; then
    LADSPA_PATH_VALUE="$(append_path "$LADSPA_PATH_VALUE" "$dir")"
  fi
done

LD_LIBRARY_PATH_VALUE=""
for dir in "$SDK_DIR/nvafx/lib" "$SDK_DIR/features/denoiser/lib" "$SDK_DIR/external/cuda/lib"; do
  if [ -d "$dir" ]; then
    LD_LIBRARY_PATH_VALUE="$(append_path "$LD_LIBRARY_PATH_VALUE" "$dir")"
  fi
done

mkdir -p "$(dirname "$ENV_FILE")"

tmpfile="$(mktemp "$ENV_FILE.XXXX")"
if [ -d "$SDK_DIR" ]; then
  printf '%s\n' "NVAFX_SDK=$SDK_DIR" > "$tmpfile"
else
  : > "$tmpfile"
fi

if [ -n "$LADSPA_PATH_VALUE" ]; then
  printf '%s\n' "LADSPA_PATH=$LADSPA_PATH_VALUE" >> "$tmpfile"
fi

if [ -n "$SM_VALUE" ]; then
  printf '%s\n' "NVAFX_SM=$SM_VALUE" >> "$tmpfile"
fi

if [ -n "$LD_LIBRARY_PATH_VALUE" ]; then
  printf '%s\n' "LD_LIBRARY_PATH=$LD_LIBRARY_PATH_VALUE" >> "$tmpfile"
fi

mv "$tmpfile" "$ENV_FILE"
chmod 644 "$ENV_FILE"
printf 'WROTE %s\n' "$ENV_FILE"
"#;

    let dropin = r#"[Service]
# Generate Maxine paths dynamically and keep the env file optional.
ExecStartPre=-%h/.config/systemd/user/generate_maxine_env.sh
EnvironmentFile=-%h/.config/systemd/user/pipewire-maxine.env
"#;

    std::fs::write(&script_path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms)?;
    }
    std::fs::write(&dropin_path, dropin)?;

    println!(
        "  Wrote Maxine PipeWire env helper: {}",
        script_path.display()
    );
    println!("  Wrote PipeWire user drop-in: {}", dropin_path.display());
    let _ = conf_dir;
    Ok(())
}

/// Find or install the Maxine LADSPA plugin, returning its absolute path.
///
/// Search order:
///   1. `~/.local/lib/ladspa/libmaxine_ladspa.so` (already installed)
///   2. `/usr/lib/ladspa/libmaxine_ladspa.so` (system-wide install)
///   3. Same directory as the current broadcast-ctl binary (freshly built from cargo)
///      → named `libbroadcast_maxine_ladspa.so` (Rust cdylib naming convention)
///      → if found here it is automatically copied to `~/.local/lib/ladspa/`
fn resolve_maxine_plugin() -> Result<String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let user_ladspa = std::path::PathBuf::from(&home).join(".local/lib/ladspa");
    let user_plugin = user_ladspa.join("libmaxine_ladspa.so");
    let system_plugin = std::path::PathBuf::from("/usr/lib/ladspa/libmaxine_ladspa.so");

    if user_plugin.exists() {
        return Ok(user_plugin.to_string_lossy().into_owned());
    }
    if system_plugin.exists() {
        return Ok(system_plugin.to_string_lossy().into_owned());
    }

    // Check next to the current binary (cargo target dir after `cargo build --release`)
    let cargo_built = std::env::current_exe().ok().and_then(|p| {
        p.parent()
            .map(|dir| dir.join("libbroadcast_maxine_ladspa.so"))
    });

    if let Some(ref built_so) = cargo_built {
        if built_so.exists() {
            // Auto-install to user LADSPA dir
            std::fs::create_dir_all(&user_ladspa)?;
            std::fs::copy(built_so, &user_plugin).map_err(|e| {
                anyhow::anyhow!(
                    "Built Maxine plugin found at {} but could not install to {}: {e}",
                    built_so.display(),
                    user_plugin.display()
                )
            })?;
            println!(
                "  ✓ Installed Maxine plugin: {} → {}",
                built_so.display(),
                user_plugin.display()
            );
            return Ok(user_plugin.to_string_lossy().into_owned());
        }
    }

    anyhow::bail!(
        "NVIDIA Maxine LADSPA plugin not found.\n\
         Build it first:\n\
         \n\
         \x20  cargo build --release -p broadcast-maxine-ladspa\n\
         \n\
         The build requires the NVIDIA Audio Effects SDK:\n\
         \x20  https://developer.nvidia.com/nvidia-audio-effects-sdk\n\
         \x20  export NVAFX_SDK=/path/to/sdk && cargo build --release -p broadcast-maxine-ladspa\n\
         \n\
         Then re-run: broadcast-ctl install-config --apply"
    )
}

fn write_maxine_configs(conf_dir: &std::path::Path, intensity: f32) -> Result<()> {
    let _plugin_path = resolve_maxine_plugin()?;
    let maxine_nodes = NodeNames::for_backend(Backend::Maxine);
    write_maxine_systemd_env(conf_dir)?;

    let input_conf = format!(
        r#"context.modules = [
  {{
    name = libpipewire-module-filter-chain
    flags = [ nofail ]
    args = {{
      node.description = "Clean Mic (Maxine)"
      media.name        = "Clean Mic (Maxine)"
      filter.graph = {{
        nodes = [
          {{
            type   = ladspa
            name   = maxine_denoiser
            plugin = "libmaxine_ladspa"
            label  = maxine_denoiser_mono
            control = {{
              "Intensity" = {intensity}
            }}
          }}
        ]
      }}
      capture.props = {{
        node.name    = "{input_capture}"
        node.passive = true
        audio.rate   = 48000
      }}
      playback.props = {{
        node.name    = "{input_source}"
        media.class  = Audio/Source
        audio.rate   = 48000
      }}
    }}
  }}
]
"#,
        intensity = intensity,
        input_capture = maxine_nodes.input_capture,
        input_source = maxine_nodes.filtered_source_name(),
    );

    let output_conf = format!(
        r#"context.modules = [
  {{
    name = libpipewire-module-filter-chain
    flags = [ nofail ]
    args = {{
      node.description = "Broadcast Filter (Maxine)"
      media.name        = "Broadcast Filter (Maxine)"
      filter.graph = {{
        nodes = [
          {{
            type   = ladspa
            name   = maxine_denoiser
            plugin = "libmaxine_ladspa"
            label  = maxine_denoiser_stereo
            control = {{
              "Intensity" = {intensity}
            }}
          }}
        ]
      }}
      capture.props = {{
        node.name    = "{output_sink}"
        media.class  = Audio/Sink
        audio.rate   = 48000
      }}
      playback.props = {{
        node.name    = "{output_playback}"
        node.passive = true
        audio.rate   = 48000
      }}
    }}
  }}
]
"#,
        intensity = intensity,
        output_sink = maxine_nodes.output_sink,
        output_playback = maxine_nodes.output_playback,
    );

    std::fs::write(conf_dir.join("50-maxine-input.conf"), input_conf)?;
    std::fs::write(conf_dir.join("50-maxine-output.conf"), output_conf)?;
    // Remove DeepFilter configs to avoid both loading simultaneously
    let _ = std::fs::remove_file(conf_dir.join("50-deepfilter-input.conf"));
    let _ = std::fs::remove_file(conf_dir.join("50-deepfilter-output.conf"));
    println!("  Wrote NVIDIA Maxine config (GPU-accelerated noise suppression)");
    Ok(())
}
