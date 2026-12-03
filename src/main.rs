//! Standalone X11 + Intel VA-API + PipeWire remote desktop host speaking the 0WD0/stream-* v1
//! QUIC protocol (interoperable with StreamClient.app and 0WD0/stream-client-android).

mod audio_pw;
mod bitrate;
mod capture;
mod creds;
mod encoder;
mod server;
mod video_vaapi;
mod wayland_backend;
mod x11_backend;

use clap::{Parser, Subcommand, ValueEnum};
use creds::{CredentialStore, format_uuid};
use server::{DisplayBackend, HostConfig};
use std::net::SocketAddr;
use std::path::PathBuf;
use video_vaapi::VideoEncoder;
use wayland_backend::WaylandMode;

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
#[command(name = "stream-host-x11", version, about = "Linux X11 + Wayland QUIC remote desktop host for 0WD0/stream-* v1 (VA-API / NVENC / x264-x265)")]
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
        /// UDP address and port to bind.
        #[arg(long, default_value = "0.0.0.0:47990")]
        bind: SocketAddr,

        /// Display & capture backend: auto (Wayland if WAYLAND_DISPLAY is active, else X11),
        /// x11 (MIT-SHM + XTest), wayland (auto Mutter/Portal), mutter (headless GNOME), portal (universal xdg-desktop-portal).
        #[arg(long, value_enum, default_value_t = BackendArg::Auto)]
        backend: BackendArg,

        /// X11 DISPLAY to capture and inject input into (used by --backend x11).
        #[arg(long, default_value = ":0")]
        display: String,

        /// Display name reported in HOST_INFO.
        #[arg(long)]
        name: Option<String>,

        /// Initial video RS-FEC parity percentage (0..=25).
        #[arg(long, default_value_t = 15)]
        fec: u8,

        /// Disable PipeWire audio capture and microphone uplink.
        #[arg(long, default_value_t = false)]
        no_audio: bool,

        /// Video encoder backend (auto probes VA-API -> NVENC -> software x264/x265).
        #[arg(long, value_enum, default_value_t = EncoderArg::Auto)]
        encoder: EncoderArg,

        /// Do not auto-switch XRandR display resolution to match client stream requests.
        #[arg(long, default_value_t = false)]
        no_mode_switch: bool,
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
    },

    /// List enrolled client credentials.
    List,

    /// Revoke an enrolled client by principal UUID (with or without dashes).
    Revoke {
        principal: String,
    },

    /// Show host UUID, SPKI SHA-256 pin, and enrolled client count.
    Info,
}

fn expand_state_dir(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn parse_uuid_loose(s: &str) -> Result<[u8; 16], String> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return Err("principal UUID must contain 32 hex characters".into());
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| "invalid hex in principal UUID")?;
    }
    Ok(out)
}

fn default_host_name() -> String {
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
        let name = raw.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "stream-host-x11".to_owned())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let state_dir = expand_state_dir(&cli.state_dir);
    let store = match CredentialStore::open(&state_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error opening state dir {}: {e}", state_dir.display());
            std::process::exit(1);
        }
    };

    match cli.command {
        Commands::Serve {
            bind,
            backend,
            display,
            name,
            fec,
            no_audio,
            encoder,
            no_mode_switch,
        } => {
            let resolved_encoder = match encoder {
                EncoderArg::Auto => VideoEncoder::auto_detect(),
                EncoderArg::Vaapi => VideoEncoder::Vaapi,
                EncoderArg::Nvenc => VideoEncoder::Nvenc,
                EncoderArg::Software => VideoEncoder::Software,
            };
            let resolved_backend = match backend {
                BackendArg::X11 => DisplayBackend::X11,
                BackendArg::Wayland => DisplayBackend::Wayland(WaylandMode::Auto),
                BackendArg::Mutter => DisplayBackend::Wayland(WaylandMode::Mutter),
                BackendArg::Portal => DisplayBackend::Wayland(WaylandMode::Portal),
                BackendArg::Auto => {
                    if std::env::var_os("WAYLAND_DISPLAY").is_some()
                        && wayland_backend::is_available(WaylandMode::Auto)
                    {
                        DisplayBackend::Wayland(WaylandMode::Auto)
                    } else {
                        DisplayBackend::X11
                    }
                }
            };
            let cfg = HostConfig {
                bind,
                backend: resolved_backend,
                display_env: display,
                state_dir: state_dir.clone(),
                host_name: name.unwrap_or_else(default_host_name),
                fec_pct: fec.min(25),
                enable_audio: !no_audio,
                auto_mode: !no_mode_switch,
                encoder: resolved_encoder,
            };
            if let Err(e) = server::run_server(store, cfg).await {
                eprintln!("server error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Invite {
            host,
            port,
            ttl,
            view_only,
        } => match store.create_invitation(host.as_deref(), port, ttl, view_only) {
            Ok(uri) => println!("{uri}"),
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
                Ok(true) => println!("Revoked {}", format_uuid(&id)),
                Ok(false) => {
                    eprintln!("Principal not found or already revoked: {}", format_uuid(&id));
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
