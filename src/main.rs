//! Thin CLI composing `stream-host-server` with pluggable Linux display backends
//! (`stream-host-x11`, `stream-host-wayland`), hardware/software encoding (`stream-host-encode`),
//! and PipeWire/PulseAudio audio (`stream-host-audio`) for the `gegenbild/stream-*` v1 QUIC protocol.

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use stream_host_core::HostBackend;
use stream_host_encode::{EncoderPreference, FecMode, probe_capabilities};
use stream_host_server::{
    CredentialStore, HostConfig, ServerAudioConfig, format_uuid, notify_live_revoke,
    parse_uuid_loose, run_server,
};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum EncoderArg {
    Auto,
    Vaapi,
    Nvenc,
    Software,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BackendArg {
    Auto,
    X11,
    Wayland,
    Mutter,
    Portal,
}

#[derive(Parser)]
#[command(
    name = "stream-host-linux",
    version,
    about = "General-purpose Linux (X11 + Wayland) QUIC v1 remote desktop host for gegenbild/stream-*"
)]
struct Cli {
    /// Directory storing host identity, TLS cert/key, invitations, and enrolled clients.
    #[arg(long, global = true, default_value = "~/.local/state/stream-host")]
    state_dir: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the QUIC streaming & pairing server.
    Serve {
        /// UDP address and port to bind (`[::]:47990` enables dual-stack IPv4+IPv6 with auto IPv4 fallback).
        #[arg(long, default_value = "[::]:47990")]
        bind: SocketAddr,

        /// Display & capture backend: auto (Wayland if WAYLAND_DISPLAY is active, else X11),
        /// x11 (MIT-SHM + XTest), wayland (auto Mutter/Portal), mutter (GNOME), portal (universal xdg-desktop-portal).
        #[arg(long, value_enum, default_value_t = BackendArg::Auto)]
        backend: BackendArg,

        /// X11 DISPLAY to capture and inject input into (used by --backend x11).
        #[arg(long, default_value = ":0")]
        display: String,

        /// Display name reported in HOST_INFO.
        #[arg(long)]
        name: Option<String>,

        /// Video RS-FEC policy: fixed percentage (0..=25) or adaptive (`auto`, `auto:20`).
        #[arg(long, default_value = "auto:20")]
        fec: String,

        /// Disable desktop audio capture and microphone uplink.
        #[arg(long, default_value_t = false)]
        no_audio: bool,

        /// Disable microphone uplink while keeping desktop audio downlink.
        #[arg(long, default_value_t = false)]
        no_microphone: bool,

        /// Keep host local speakers active instead of routing desktop audio to an isolated virtual sink.
        #[arg(long, default_value_t = false)]
        local_audio: bool,

        /// Explicit PulseAudio / PipeWire sink or monitor name to capture desktop audio from.
        #[arg(long)]
        audio_sink: Option<String>,

        /// Video encoder preference (auto probes VA-API -> NVENC -> software per negotiated codec).
        #[arg(long, value_enum, default_value_t = EncoderArg::Auto)]
        encoder: EncoderArg,

        /// Explicit DRM render device for VA-API (e.g. /dev/dri/renderD129). Defaults to auto-discovery.
        #[arg(long)]
        render_device: Option<String>,

        /// Do not auto-switch XRandR display resolution to match client stream requests.
        #[arg(long, default_value_t = false)]
        no_mode_switch: bool,

        /// Expose an on-demand virtual display entry (Mutter-Virtual) in Wayland Mutter mode.
        #[arg(long, default_value_t = false)]
        virtual_display: bool,
    },

    /// Generate a single-use sunshine://pair/v1/... invitation URI.
    Invite {
        /// Public or LAN host hint embedded in the URI (e.g. host.example.com or 192.168.1.10).
        #[arg(long)]
        host: Option<String>,

        /// Port embedded in the URI (use external port if behind NAT/relay).
        #[arg(long, default_value_t = 47990)]
        port: u16,

        /// Invitation lifetime in seconds (1..=300).
        #[arg(long, default_value_t = 300)]
        ttl: u16,

        /// Restrict client to view-only (disallow keyboard/mouse input).
        #[arg(long, default_value_t = false)]
        view_only: bool,

        /// Render a terminal QR code via `qrencode` in addition to printing the URI.
        #[arg(long, default_value_t = false)]
        qr: bool,
    },

    /// List enrolled client credentials.
    List,

    /// Revoke an enrolled client by principal UUID and immediately disconnect active sessions.
    Revoke { principal: String },

    /// Show host UUID, SPKI SHA-256 pin, and enrolled client count.
    Info,

    /// Probe GPU encoders, display backends, audio tools, and environment readiness.
    Doctor {
        /// Output machine-readable JSON diagnostics.
        #[arg(long, default_value_t = false)]
        json: bool,

        /// X11 DISPLAY to probe.
        #[arg(long, default_value = ":0")]
        display: String,

        /// Optional explicit DRM render device to probe for VA-API.
        #[arg(long)]
        render_device: Option<String>,
    },
}

fn expand_state_dir(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn default_host_name() -> String {
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
        let name = raw.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "stream-host-linux".to_owned())
}

fn build_backend(
    arg: BackendArg,
    display_env: String,
    auto_mode: bool,
    virtual_display: bool,
    state_dir: &Path,
) -> Result<Arc<dyn HostBackend>, String> {
    #[cfg(not(feature = "x11"))]
    let _ = (&display_env, auto_mode);
    #[cfg(not(feature = "wayland"))]
    let _ = (state_dir, virtual_display);

    match arg {
        BackendArg::X11 => {
            #[cfg(feature = "x11")]
            {
                Ok(Arc::new(stream_host_x11::X11Backend::new(
                    display_env,
                    auto_mode,
                )))
            }
            #[cfg(not(feature = "x11"))]
            {
                Err("X11 backend disabled at compile time (rebuild with --features x11)".into())
            }
        }
        BackendArg::Wayland | BackendArg::Mutter | BackendArg::Portal => {
            #[cfg(feature = "wayland")]
            {
                let mode = match arg {
                    BackendArg::Mutter => stream_host_wayland::WaylandMode::Mutter,
                    BackendArg::Portal => stream_host_wayland::WaylandMode::Portal,
                    _ => stream_host_wayland::WaylandMode::Auto,
                };
                Ok(Arc::new(stream_host_wayland::WaylandBackend::new(
                    mode,
                    state_dir.to_path_buf(),
                    virtual_display,
                )))
            }
            #[cfg(not(feature = "wayland"))]
            {
                Err(
                    "Wayland backend disabled at compile time (rebuild with --features wayland)"
                        .into(),
                )
            }
        }
        BackendArg::Auto => {
            #[cfg(feature = "wayland")]
            {
                if std::env::var_os("WAYLAND_DISPLAY").is_some()
                    && stream_host_wayland::is_available(stream_host_wayland::WaylandMode::Auto)
                {
                    return Ok(Arc::new(stream_host_wayland::WaylandBackend::new(
                        stream_host_wayland::WaylandMode::Auto,
                        state_dir.to_path_buf(),
                        virtual_display,
                    )));
                }
            }
            #[cfg(feature = "x11")]
            {
                Ok(Arc::new(stream_host_x11::X11Backend::new(
                    display_env,
                    auto_mode,
                )))
            }
            #[cfg(all(not(feature = "x11"), feature = "wayland"))]
            {
                Ok(Arc::new(stream_host_wayland::WaylandBackend::new(
                    stream_host_wayland::WaylandMode::Auto,
                    state_dir.to_path_buf(),
                    virtual_display,
                )))
            }
            #[cfg(all(not(feature = "x11"), not(feature = "wayland")))]
            {
                Err("no display backend enabled (enable x11 or wayland Cargo feature)".into())
            }
        }
    }
}

fn print_terminal_qr(uri: &str) {
    match Command::new("qrencode")
        .args(["-t", "ANSIUTF8", "-m", "1"])
        .stdin(Stdio::piped())
        .spawn()
    {
        Ok(mut child) => {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(uri.as_bytes());
            }
            let _ = child.wait();
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("tip: install `qrencode` to display terminal QR codes (e.g. apt install qrencode)");
        }
        Err(e) => {
            eprintln!("qrencode failed: {e}");
        }
    }
}

fn command_exists(name: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {name} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

#[derive(Serialize)]
struct DoctorRenderNode {
    path: String,
    vaapi_h264: bool,
    vaapi_hevc: bool,
}

#[derive(Serialize)]
struct DoctorReport {
    version: &'static str,
    arch: &'static str,
    os: &'static str,
    cpus: usize,
    features: Vec<&'static str>,
    render_devices: Vec<DoctorRenderNode>,
    nvenc_h264: bool,
    nvenc_hevc: bool,
    software_h264: bool,
    software_hevc: bool,
    x11_connected: bool,
    x11_displays: usize,
    wayland_compiled: bool,
    wayland_display_set: bool,
    wayland_dbus_ok: bool,
    wayland_mutter_ready: bool,
    wayland_portal_ready: bool,
    audio_libopus: bool,
    audio_libopus_path: Option<String>,
    audio_pactl: bool,
    audio_parec: bool,
    audio_pw_record: bool,
    audio_pw_cat: bool,
    audio_pacat: bool,
    has_qrencode: bool,
}

fn run_doctor(json_out: bool, display_env: &str, render_device: Option<&str>) {
    let mut features = Vec::new();
    if cfg!(feature = "x11") {
        features.push("x11");
    }
    if cfg!(feature = "wayland") {
        features.push("wayland");
    }
    if cfg!(feature = "audio") {
        features.push("audio");
    }

    let enc = probe_capabilities(render_device);

    #[cfg(feature = "x11")]
    let (x11_connected, x11_displays) = {
        let x = stream_host_x11::probe_diagnostics(display_env);
        (x.connected, x.displays)
    };
    #[cfg(not(feature = "x11"))]
    let (x11_connected, x11_displays) = {
        let _ = display_env;
        (false, 0)
    };

    #[cfg(feature = "wayland")]
    let wl = stream_host_wayland::probe_diagnostics();
    #[cfg(not(feature = "wayland"))]
    let wl = (false, std::env::var_os("WAYLAND_DISPLAY").is_some(), false, false, false);

    #[cfg(feature = "wayland")]
    let (wl_compiled, wl_env, wl_dbus, wl_mutter, wl_portal) = (
        wl.compiled_in,
        wl.wayland_display_set,
        wl.dbus_ok,
        wl.mutter_ready,
        wl.portal_ready,
    );
    #[cfg(not(feature = "wayland"))]
    let (wl_compiled, wl_env, wl_dbus, wl_mutter, wl_portal) = wl;

    #[cfg(feature = "audio")]
    let (a_opus, a_path, a_pactl, a_parec, a_pwrec, a_pwcat, a_pacat) = {
        let a = stream_host_audio::probe_audio_environment();
        (
            a.libopus_loaded,
            a.libopus_path,
            a.has_pactl,
            a.has_parec,
            a.has_pw_record,
            a.has_pw_cat,
            a.has_pacat,
        )
    };
    #[cfg(not(feature = "audio"))]
    let (a_opus, a_path, a_pactl, a_parec, a_pwrec, a_pwcat, a_pacat) =
        (false, None, false, false, false, false, false);

    let report = DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        arch: std::env::consts::ARCH,
        os: std::env::consts::OS,
        cpus: std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1),
        features,
        render_devices: enc
            .render_devices
            .into_iter()
            .map(|d| DoctorRenderNode {
                path: d.path,
                vaapi_h264: d.vaapi_h264,
                vaapi_hevc: d.vaapi_hevc,
            })
            .collect(),
        nvenc_h264: enc.nvenc_h264,
        nvenc_hevc: enc.nvenc_hevc,
        software_h264: enc.software_h264,
        software_hevc: enc.software_hevc,
        x11_connected,
        x11_displays,
        wayland_compiled: wl_compiled,
        wayland_display_set: wl_env,
        wayland_dbus_ok: wl_dbus,
        wayland_mutter_ready: wl_mutter,
        wayland_portal_ready: wl_portal,
        audio_libopus: a_opus,
        audio_libopus_path: a_path,
        audio_pactl: a_pactl,
        audio_parec: a_parec,
        audio_pw_record: a_pwrec,
        audio_pw_cat: a_pwcat,
        audio_pacat: a_pacat,
        has_qrencode: command_exists("qrencode"),
    };

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
        );
        return;
    }

    println!(
        "stream-host-linux {} ({}/{}, {} CPUs, features=[{}])",
        report.version,
        report.os,
        report.arch,
        report.cpus,
        report.features.join(", ")
    );
    println!("Encoders:");
    if report.render_devices.is_empty() {
        println!("  VA-API:   none (/dev/dri/renderD* not present)");
    } else {
        for d in &report.render_devices {
            println!(
                "  VA-API:   {} (h264={}, hevc={})",
                d.path, d.vaapi_h264, d.vaapi_hevc
            );
        }
    }
    println!(
        "  NVENC:    h264={}, hevc={}",
        report.nvenc_h264, report.nvenc_hevc
    );
    println!(
        "  Software: h264={}, hevc={}",
        report.software_h264, report.software_hevc
    );
    println!("Display backends:");
    println!(
        "  X11:      connected={} displays={}",
        report.x11_connected, report.x11_displays
    );
    println!(
        "  Wayland:  compiled={} env={} dbus={} mutter={} portal={}",
        report.wayland_compiled,
        report.wayland_display_set,
        report.wayland_dbus_ok,
        report.wayland_mutter_ready,
        report.wayland_portal_ready
    );
    println!("Audio & CLI:");
    println!(
        "  libopus={} ({}) pactl={} parec={} pw-record={} pw-cat={} pacat={}",
        report.audio_libopus,
        report.audio_libopus_path.as_deref().unwrap_or("none"),
        report.audio_pactl,
        report.audio_parec,
        report.audio_pw_record,
        report.audio_pw_cat,
        report.audio_pacat
    );
    println!("  qrencode={}", report.has_qrencode);
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    if let Commands::Doctor {
        json,
        display,
        render_device,
    } = cli.command
    {
        run_doctor(json, &display, render_device.as_deref());
        return;
    }

    let state_dir = expand_state_dir(&cli.state_dir);
    let store = match CredentialStore::open(&state_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error opening state dir {}: {e}", state_dir.display());
            std::process::exit(1);
        }
    };

    match cli.command {
        Commands::Doctor { .. } => unreachable!(),
        Commands::Serve {
            bind,
            backend,
            display,
            name,
            fec,
            no_audio,
            no_microphone,
            local_audio,
            audio_sink,
            encoder,
            render_device,
            no_mode_switch,
            virtual_display,
        } => {
            let fec_mode = match FecMode::parse(&fec) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("invalid --fec: {e}");
                    std::process::exit(2);
                }
            };
            let encoder_pref = match encoder {
                EncoderArg::Auto => EncoderPreference::Auto,
                EncoderArg::Vaapi => EncoderPreference::Vaapi,
                EncoderArg::Nvenc => EncoderPreference::Nvenc,
                EncoderArg::Software => EncoderPreference::Software,
            };
            let resolved_backend = match build_backend(
                backend,
                display,
                !no_mode_switch,
                virtual_display,
                &state_dir,
            ) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("backend error: {e}");
                    std::process::exit(1);
                }
            };
            let cfg = HostConfig {
                bind,
                host_name: name.unwrap_or_else(default_host_name),
                fec_mode,
                audio: ServerAudioConfig {
                    enabled: !no_audio,
                    enable_mic: !no_audio && !no_microphone,
                    local_audio,
                    audio_sink,
                },
                encoder: encoder_pref,
                render_device,
            };
            if let Err(e) = run_server(store, cfg, resolved_backend).await {
                eprintln!("server error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Invite {
            host,
            port,
            ttl,
            view_only,
            qr,
        } => match store.create_invitation(host.as_deref(), port, ttl, view_only) {
            Ok(uri) => {
                println!("{uri}");
                if qr {
                    print_terminal_qr(&uri);
                }
            }
            Err(e) => {
                eprintln!("invite error: {e}");
                std::process::exit(1);
            }
        },
        Commands::List => {
            let clients = store.list_clients();
            if clients.is_empty() {
                println!("No enrolled clients.");
            } else {
                for c in clients {
                    println!(
                        "{}  enabled={}  epoch={}  gen={}  perms=0x{:x}  name={}",
                        format_uuid(&c.principal_id),
                        c.enabled,
                        c.epoch,
                        c.generation,
                        c.permissions,
                        c.name
                    );
                }
            }
        }
        Commands::Revoke { principal } => match parse_uuid_loose(&principal) {
            Ok(id) => match store.revoke_client(&id) {
                Ok(true) => {
                    let live = notify_live_revoke(&state_dir, &id);
                    if live {
                        println!(
                            "Revoked {} (active sessions disconnected)",
                            format_uuid(&id)
                        );
                    } else {
                        println!("Revoked {}", format_uuid(&id));
                    }
                }
                Ok(false) => {
                    eprintln!(
                        "Principal not found or already revoked: {}",
                        format_uuid(&id)
                    );
                    std::process::exit(1);
                }
                Err(e) => {
                    eprintln!("revoke error: {e}");
                    std::process::exit(1);
                }
            },
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        Commands::Info => {
            let pin: String = store
                .host_pin()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let active_count = store.list_clients().iter().filter(|c| c.enabled).count();
            println!("host_id: {}", format_uuid(&store.host_id()));
            println!("host_pin: {pin}");
            println!("enrolled_clients: {active_count}");
            println!("state_dir: {}", state_dir.display());
        }
    }
}
