//! The devserver <-> desktop contract for one reverse tunnel.
//!
//! Direction is the load-bearing constraint: a devserver never dials a
//! desktop. Every hop here is therefore desktop-initiated, and the devserver
//! only ever asks for something over a channel the desktop already opened.
//!
//! One `cs tunnel` invocation drives three legs:
//!
//! 1. TRIGGER (fire-and-forget). The control-socket handler pushes a
//!    `tunnel_open` window_command to the terminal's own window over the
//!    tenant `/ws`. Addressing the window is also how the app is chosen:
//!    every app showing the window (the one desktop process whose webview it
//!    is, and any phone app showing it) gets the trigger, and the first to
//!    dial the control socket back takes the tunnel; a later dial is answered
//!    409, and one after the tunnel has ended 404. A socket that leaves before
//!    its first frame leaves the tunnel to the next app that dials; once an
//!    app has answered, its leaving ends the tunnel. The phone apps wait
//!    before they answer, so a desktop showing the window normally answers
//!    first.
//! 2. CONTROL (one WebSocket per tunnel, desktop-dialed). Its first frame is
//!    the acknowledgement `cs` is blocked on: [`ControlFrame::Ready`] with the
//!    bound address, or [`ControlFrame::Failed`] with the reason. Afterwards
//!    the socket carries nothing but its own liveness, which is the point: it
//!    is the lifetime anchor in both directions. `cs` exits -> the devserver
//!    drops the registration and closes it -> the desktop tears the listener
//!    down. The desktop dies -> the socket drops -> the devserver fails the
//!    blocked `cs`.
//! 3. DATA (one WebSocket per accepted connection, desktop-dialed). Binary
//!    frames are raw TCP bytes in both directions. When the trigger advertises
//!    `TunnelOpen::half_close` and the desktop answers with
//!    [`HALF_CLOSE_PARAM`], a Text [`HALF_CLOSE_MARKER`] ends only the sender's
//!    direction; Binary data after that marker is discarded. A missing
//!    advertisement selects the both-directions-close contract. A gateway
//!    bridge closes a data leg after its shared 300-second both-directions idle
//!    window, while the reverse-tunnel adapters impose no idle deadline on a
//!    direct leg. The devserver dials `127.0.0.1:{devserver_port}` when the
//!    socket opens and splices.
//!
//! A plain GET of [`STATE_PATH`] reads where a tunnel stands
//! ([`TunnelState`]). A gateway answers a WebSocket upgrade itself and closes
//! on any devserver refusal, so the 409 and 404 above reach only a direct
//! dial; the phone apps ask the state after their wait instead, and leave a
//! tunnel another app holds, or one that has ended, before they bind.
//!
//! All three paths live under `/api/library/*` deliberately:
//! `/api/devserver/*` is 404'd by the gateway on the public wildcard, so a
//! control surface there could never work for a gateway-attached desktop.

use serde::{Deserialize, Serialize};

use crate::spec::{Proto, TunnelSpec};

/// Per-tunnel control socket. Query: `?tunnel=<id>`.
pub const CONTROL_PATH: &str = "/api/library/tunnel/control";

/// Per-connection data socket. Query: `?tunnel=<id>&conn=<id>`.
pub const CONN_PATH: &str = "/api/library/tunnel/conn";

/// Where a tunnel stands, asked with a plain GET. Query: `?tunnel=<id>`.
/// Answered `200` with a [`StateAnswer`]: a gateway relays a plain answer as
/// it is, while it answers a WebSocket upgrade itself, so an app reached
/// through one learns here, and not from a control dial, that another app
/// holds the tunnel or that it has ended.
pub const STATE_PATH: &str = "/api/library/tunnel/state";

/// Query parameter naming the tunnel on each path.
pub const TUNNEL_PARAM: &str = "tunnel";

/// Query parameter naming one accepted connection on [`CONN_PATH`].
pub const CONN_PARAM: &str = "conn";

/// Boolean [`CONN_PATH`] query parameter advertising desktop half-close
/// support to the devserver.
pub const HALF_CLOSE_PARAM: &str = "half_close";

/// Text data frame representing end-of-stream in the sender's direction.
pub const HALF_CLOSE_MARKER: &str = "half_close";

/// The value a devserver built with this crate advertises in
/// [`TunnelOpen::half_close`]. The desktop does not read this constant; its
/// support is expressed by [`HALF_CLOSE_PARAM`] on each data-leg URL.
pub const HALF_CLOSE_SUPPORTED: bool = true;

/// How long the devserver waits for the desktop to answer the trigger with a
/// control socket before giving up and failing `cs`. Long enough for a webview
/// to be woken and a WebSocket to be established over a gateway hop, short
/// enough that a browser-only viewer (which will never answer) fails while the
/// user is still watching.
pub const READY_TIMEOUT_SECS: u64 = 10;

/// Largest data frame either side emits. Reads are chunked to this, so it
/// doubles as the receive cap: anything larger means a peer that is not
/// speaking this protocol.
pub const MAX_DATA_FRAME_BYTES: usize = 64 * 1024;

/// Where a tunnel stands, as [`STATE_PATH`] answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelState {
    /// Registered, no control socket is attached and no app has answered:
    /// an app may answer.
    Waiting,
    /// A control socket is attached: an app has dialed back and holds it.
    Held,
    /// Not registered (never was, or its `cs tunnel` has ended), or the app
    /// that answered has left.
    Ended,
}

/// The body of a [`STATE_PATH`] answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateAnswer {
    pub state: TunnelState,
}

/// The `tunnel_open` window_command payload: the trigger the SPA hands to its
/// native host. It carries everything the desktop needs to act without a
/// second round-trip, and no capability of its own: the desktop resolves WHICH
/// devserver to dial from the window's own connection record, never from these
/// fields. A page that forges this command can therefore only ask its own
/// devserver to do what its own devserver could already ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelOpen {
    /// Server-minted, unguessable. Names the registration the control and data
    /// sockets attach to.
    pub tunnel_id: String,
    pub proto: Proto,
    /// Rendered bind address (`127.0.0.1`, `::1`, ...), not the port.
    pub bind_addr: String,
    pub desktop_port: u16,
    pub devserver_port: u16,
    /// Whether the devserver supports half-close markers on data legs. An
    /// absent field selects the both-directions contract.
    #[serde(default)]
    pub half_close: bool,
}

impl TunnelOpen {
    pub fn from_spec(tunnel_id: impl Into<String>, spec: &TunnelSpec) -> Self {
        Self {
            tunnel_id: tunnel_id.into(),
            proto: spec.proto,
            bind_addr: spec.bind_addr.to_string(),
            desktop_port: spec.desktop_port,
            devserver_port: spec.devserver_port,
            half_close: HALF_CLOSE_SUPPORTED,
        }
    }
}

/// Text frames on the control socket. Additive by serde tag, like the rest of
/// the project's JSON contracts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlFrame {
    /// Desktop -> devserver, first frame on success. `bound` is the actual
    /// listening authority, which matters when the request asked for port 0.
    Ready { bound: String },
    /// Desktop -> devserver, first frame on failure. The listener never came
    /// up; the reason is user-facing (a port collision or another listener
    /// setup failure).
    Failed { message: String },
    /// Devserver -> desktop: stop listening and drop every bridge. Sent when
    /// the foreground `cs tunnel` ends, so the desktop learns the difference
    /// between an orderly close and a dropped connection.
    Close { reason: String },
}

/// How a tunnel ended, as reported back to the blocked `cs tunnel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelEnd {
    /// The `cs` client went away (Ctrl-C, or its process died). The normal
    /// exit: the command's lifetime IS the tunnel's lifetime.
    ClientGone,
    /// The control socket of the app holding the tunnel, the desktop or a
    /// phone app, dropped while the tunnel was live: the app quit or lost
    /// its connection, or a phone app left the foreground.
    DesktopGone,
}

impl TunnelEnd {
    pub fn close_reason(&self) -> &'static str {
        match self {
            TunnelEnd::ClientGone => "cs tunnel exited",
            TunnelEnd::DesktopGone => "desktop or phone app disconnected",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::parse_spec;

    #[test]
    fn control_frames_round_trip_by_tag() {
        let ready = ControlFrame::Ready {
            bound: "127.0.0.1:8080".into(),
        };
        let raw = serde_json::to_string(&ready).unwrap();
        assert_eq!(raw, r#"{"type":"ready","bound":"127.0.0.1:8080"}"#);
        assert_eq!(serde_json::from_str::<ControlFrame>(&raw).unwrap(), ready);

        let failed = ControlFrame::Failed {
            message: "address already in use".into(),
        };
        assert_eq!(
            serde_json::from_str::<ControlFrame>(&serde_json::to_string(&failed).unwrap()).unwrap(),
            failed
        );
    }

    #[test]
    fn an_unknown_frame_tag_is_a_decode_error_not_a_silent_default() {
        assert!(serde_json::from_str::<ControlFrame>(r#"{"type":"nope"}"#).is_err());
    }

    #[test]
    fn tunnel_open_carries_the_spec_verbatim() {
        let spec = parse_spec("8080:3000", Proto::Tcp).unwrap();
        let open = TunnelOpen::from_spec("tun-abc", &spec);
        assert_eq!(open.tunnel_id, "tun-abc");
        assert_eq!(open.bind_addr, "127.0.0.1");
        assert_eq!(open.desktop_port, 8080);
        assert_eq!(open.devserver_port, 3000);
        assert_eq!(open.proto, Proto::Tcp);
        assert!(open.half_close);
    }

    #[test]
    fn an_absent_half_close_advertisement_defaults_to_false() {
        let raw = r#"{
            "tunnel_id":"tun-abc",
            "proto":"tcp",
            "bind_addr":"127.0.0.1",
            "desktop_port":8080,
            "devserver_port":3000
        }"#;
        let open: TunnelOpen = serde_json::from_str(raw).unwrap();
        assert!(!open.half_close);
    }

    #[test]
    fn end_reasons_are_distinguishable_to_the_desktop() {
        assert_ne!(
            TunnelEnd::ClientGone.close_reason(),
            TunnelEnd::DesktopGone.close_reason()
        );
    }
}
