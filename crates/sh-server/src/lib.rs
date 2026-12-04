//! Backend-agnostic `gegenbild/stream-*` v1 QUIC streaming & pairing server.
//! Pass any `Arc<dyn sh_types::HostBackend>` (X11, Wayland Mutter/Portal, or custom compositor)
//! into `run_server`.

pub mod creds;
pub mod pipeline;
pub mod server;

pub use creds::{CredentialStore, format_uuid};
pub use server::{HostConfig, run_server};
