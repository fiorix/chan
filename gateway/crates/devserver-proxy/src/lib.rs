//! devserver-proxy: public-facing service at the configured tunnel origin's
//! host, proxy.{domain}, and the node's wildcard, *.{proxy}.proxy.{domain}.
//!
//! Two required TCP listeners and one optional internal listener share the
//! process:
//!
//!   * `bind_addr` (proxy.{domain} apex + *.{proxy}.proxy.{domain} wildcard):
//!     axum HTTP. The wildcard host carries the tenant reverse-proxy
//!     surface; the apex carries `/healthz` and `/readyz` only.
//!     A single router dispatches on the `Host` header. devserver-proxy
//!     reads no identity-service session cookie. Identity-signed entry
//!     credentials are exchanged through a fixed body-only POST, then the
//!     browser uses a host-only opaque `__Host-devserver_gate` cookie.
//!
//!   * `tunnel_bind_addr` (proxy.{domain} tunnel ingress, behind a TLS edge
//!     forwarding `/v1/tunnel` over h2c): h2c handshake for chan-tunnel
//!     clients. Embeds `chan_tunnel_server` as a library and shares
//!     the same in-process `Registry` with the public side.
//!
//!   * `tls_ask_bind_addr` (optional, disabled when unset): internal-only
//!     `GET /tls-ask?domain=<host>` admission endpoint for an edge using
//!     on-demand TLS. Returns `200 OK` only while `FleetReady` and only for
//!     an exact `{owner}--{disc}` host backed by a live tunnel.
//!
//! No SPA ships in this binary. The dashboard, sign-in surface and
//! workspace list live at gw.{domain}.

pub mod config;
pub mod control;
pub mod entry_replay;
pub mod error;
pub mod http;
pub mod identity_validator;
pub mod proxy;
pub mod registry;
pub mod session_store;
pub mod throttle_validator;

pub use config::Config;
pub use error::{Error, Result};
