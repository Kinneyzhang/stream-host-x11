//! Backend-agnostic `gegenbild/stream-*` v1 QUIC streaming & pairing server.
//! Pass any `Arc<dyn stream_host_core::HostBackend>` (X11, Wayland Mutter/Portal, mock, or custom
//! compositor) into `start_server` or `run_server`.

pub mod creds;
pub mod pipeline;
pub mod server;

pub use creds::{
    CredentialStore, EnrolledClient, StateLock, format_uuid, notify_live_revoke, parse_uuid_loose,
};
pub use server::{HostConfig, RunningServer, ServerAudioConfig, run_server, start_server};
