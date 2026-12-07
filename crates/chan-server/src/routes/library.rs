//! The launcher SPA root surface + the `/api/library/*` serve handlers.
//!
//! `web/packages/launcher` is a pure `/api/library/*` HTTP client served at the
//! devserver/library root `/`. chan-library's `host_dispatch` 404s the root
//! (it only matches workspace-tenant prefixes); this module builds the router
//! the embedder installs as the host's root fallback
//! (`WorkspaceHost::install_root_fallback`) so `/` serves the launcher and
//! `/api/library/*` reaches the library handles. It lives in chan-server, not
//! chan-library, because it serves a frontend bundle and the crate dependency
//! only flows chan-server -> chan-library.
//!
//! ONE bundle, installed on BOTH surfaces -- the headless devserver
//! (`build_devserver_app`) and the desktop loopback (`embedded.rs`) -- over the
//! shared [`WorkspaceHost`].

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Extension, FromRequestParts, RawQuery, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use chan_library::{registered_workspace_prefix, ServeConfig};
use chan_workspace::KnownWorkspace;
use futures::future::BoxFuture;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Notify};

use super::ws::PONG_FRAME;
use crate::devserver::{bytes_eq, ForceQuery};
use crate::error::{live_terminals_refusal, workspace_open_elsewhere, workspace_still_releasing};
use crate::extract::{Bytes, Json, Path as AxumPath, Query};
use crate::static_assets::{serve_launcher, serve_phone_launcher, LauncherSurface};
use crate::{
    CreateWindow, DesktopWindowOp, DevserverEntry, DevserverInput, GatewayEntry, GatewayInput,
    LauncherWorkspace, SetWorkspaceOnOutcome, TmuxRequest, TmuxWindowMark, WindowKind,
    WindowOrigin, WindowRecord, WindowSet, WireguardKeyOutcome, WorkspaceHost,
    WorkspaceLifecycleOutcome, WorkspaceStatus,
};

/// State shared by the `/api/library/workspaces` handlers: a host handle plus
/// the surface's serve address and local tenant policy. `serve_addr` is the
/// read-only/full discriminator AND the mount enabler:
///   - `Some(cell)` -- the desktop and devserver surfaces, the devserver's tunnel
///     included. Workspace MUTATION (add/on/off/rm) is served; mounting needs
///     the listen address, which the embedder fills into the `OnceLock` after it
///     binds (the install happens before the bind, so the cell is read at
///     request time).
///   - `None` -- a surface with nowhere to mount a workspace. The mutation
///     handlers answer 403 there.
///
/// A phone keeps the address for remote management while refusing local
/// workspaces through `local_workspaces_allowed`. `admission` is the surface's [`MountAdmission`], if it has one, and
/// `removal` its [`WorkspaceRemoval`].
struct LauncherState {
    host: LauncherHost,
    serve_addr: Option<Arc<OnceLock<SocketAddr>>>,
    local_workspaces_allowed: bool,
    admission: Option<MountAdmission>,
    removal: Option<WorkspaceRemoval>,
}

struct LauncherPolicy {
    bearer: Option<LauncherBearer>,
    listener_proof: Option<ListenerProof>,
    local_workspaces_allowed: bool,
    admission: Option<MountAdmission>,
    removal: Option<WorkspaceRemoval>,
    feed_gate: Option<WindowFeedGate>,
}

struct ListenerProof {
    key: Arc<[u8; 32]>,
    addr: Arc<std::sync::RwLock<Option<SocketAddr>>>,
}

/// A check the launcher's add asks before it registers a root and its on
/// before it mounts one, naming the root. An `Err` is the refusal the route
/// answers instead: 503 in the envelope, with the error's sentence. The
/// devserver's refuses every root from its stop signal on; a surface with no
/// stop of its own has none.
pub(crate) type MountAdmission = Arc<dyn Fn(&Path) -> Result<(), crate::Error> + Send + Sync>;

/// What the window set's two reads, the feed and the list, ask their surface
/// twice for each set: before they assemble it, and again once it is
/// assembled and before they send it. An `Err` says the surface publishes no
/// set: the feed sends nothing more and ends its socket, and the list and a
/// new request for the feed are answered 503 in the envelope with the
/// refusal's sentence.
///
/// The read before the assembly is for a surface that is still starting. A
/// set assembled then lacks the windows of each workspace the start has
/// still to mount, which a client reads as each of them turned off, and it
/// stays short if the start settles while it is assembled; so a refusal
/// read first stands. The read after the assembly is for a surface that has
/// begun to stop: it drains its tenants, a set assembled after that says
/// every window's tenant is gone, and the stop can land between the first
/// read and the assembly. A set admitted before the stop may still finish
/// sending. The devserver's gate refuses until its start has settled and
/// from its stop signal on; a surface with neither has none.
pub(crate) type WindowFeedGate = Arc<dyn Fn() -> Result<(), WindowFeedRefusal> + Send + Sync>;

/// Why a surface publishes no window set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowFeedRefusal {
    /// It is still starting: its set is not whole yet.
    Starting,
    /// It has begun to stop: its set does not come back in this process.
    Stopping,
}

impl WindowFeedRefusal {
    /// The sentence the list and a request for the feed answer.
    fn sentence(self) -> &'static str {
        match self {
            Self::Starting => "the devserver is starting; it publishes no window set yet",
            Self::Stopping => "the devserver is stopping; it publishes no window set",
        }
    }

    fn response(self) -> Response {
        crate::error::err(StatusCode::SERVICE_UNAVAILABLE, self.sentence().into())
    }
}

/// State of the routes that read the window set, the list and the feed: a
/// handle to the host whose set they publish and the surface's
/// [`WindowFeedGate`], if it has one.
struct WindowFeed {
    host: LauncherHost,
    gate: Option<WindowFeedGate>,
}

impl WindowFeed {
    /// The refusal of a surface that publishes no window set now.
    fn refusal(&self) -> Option<WindowFeedRefusal> {
        (self.gate.as_ref()?)().err()
    }
}

/// A surface's own removal of the workspace at a launcher prefix, with the
/// delete's `force`, which the launcher's delete runs in place of the host's.
/// A surface that keeps records of its workspaces beside the host's supplies
/// one, so that a delete settles those records by what the host answers: the
/// devserver's is its forget. A surface with no such records has none, and its
/// delete asks the host.
pub(crate) type WorkspaceRemoval = Arc<
    dyn Fn(String, bool) -> BoxFuture<'static, Result<WorkspaceLifecycleOutcome, crate::Error>>
        + Send
        + Sync,
>;

impl LauncherState {
    /// The refusal to answer instead of registering or mounting `root`, when
    /// the surface's admission refuses it.
    fn refuse_mount(&self, root: &Path) -> Option<Response> {
        let refusal = (self.admission.as_ref()?)(root).err()?;
        Some(crate::error::err(
            StatusCode::SERVICE_UNAVAILABLE,
            refusal.to_string(),
        ))
    }
}

const COMMAND_CAPABILITY_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
struct LibraryCommandCapability {
    token: String,
    window_id: String,
    tenant_prefix: String,
    expires_at: Instant,
}

struct LibraryCommandState {
    host: LauncherHost,
    bearer_required: bool,
    capabilities: std::sync::Mutex<HashMap<String, LibraryCommandCapability>>,
}

/// The `windows/watch` WS path: the one `/api/library/*` route that accepts the
/// bearer as a `?t=` query param, because a browser WebSocket cannot set an
/// `Authorization` header. Every other route requires the header (a query token
/// leaks through URL logs and the SPA `fetch` can set the header).
const WATCH_WS_PATH: &str = "/api/library/windows/watch";

/// The local-colour watch WS path -- the other `/api/library/*` route that
/// accepts the bearer as `?t=` (a browser WebSocket can't set a header), same
/// rationale as [`WATCH_WS_PATH`].
const LOCAL_COLOR_WATCH_WS_PATH: &str = "/api/library/local-color/watch";

/// The local-theme watch WS path; accepts the bearer as `?t=` for the same
/// reason as [`LOCAL_COLOR_WATCH_WS_PATH`].
const LOCAL_THEME_WATCH_WS_PATH: &str = "/api/library/local-theme/watch";

/// The launcher bearer, shared as a cell rather than a `String`: the
/// devserver's rotate verb swaps the value in place, and every gate that
/// holds a clone of the `Arc` (the launcher-management gate, the surface
/// gate, and the management router's own `require_bearer`) reads the
/// current value per request, so one write retires the old bearer on
/// every surface at once.
pub type LauncherBearer = Arc<std::sync::RwLock<String>>;

/// The handle a launcher router keeps on its host. The installed fallback
/// holds it weakly, so the router cannot keep that host alive through the
/// host's own fallback slot. A test fixture's router owns its host.
#[derive(Clone)]
enum LauncherHost {
    #[cfg(test)]
    Direct(Arc<WorkspaceHost>),
    Installed(Weak<WorkspaceHost>),
}

impl LauncherHost {
    fn upgrade(&self) -> Option<Arc<WorkspaceHost>> {
        match self {
            #[cfg(test)]
            Self::Direct(host) => Some(host.clone()),
            Self::Installed(host) => host.upgrade(),
        }
    }
}

trait LauncherHostState {
    fn launcher_host(&self) -> &LauncherHost;
}

impl LauncherHostState for LauncherHost {
    fn launcher_host(&self) -> &LauncherHost {
        self
    }
}

impl LauncherHostState for Arc<LauncherState> {
    fn launcher_host(&self) -> &LauncherHost {
        &self.host
    }
}

impl LauncherHostState for Arc<WindowFeed> {
    fn launcher_host(&self) -> &LauncherHost {
        &self.host
    }
}

impl LauncherHostState for Arc<LibraryCommandState> {
    fn launcher_host(&self) -> &LauncherHost {
        &self.host
    }
}

fn stopped_host() -> Response {
    crate::error::err(
        StatusCode::SERVICE_UNAVAILABLE,
        "the workspace host has stopped".into(),
    )
}

/// Hold a launcher host for the whole request, including WebSocket upgrades.
pub(super) struct Host(pub(super) Arc<WorkspaceHost>);

impl<S> FromRequestParts<S> for Host
where
    S: LauncherHostState + Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(_parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        state
            .launcher_host()
            .upgrade()
            .map(Self)
            .ok_or_else(stopped_host)
    }
}

/// Build the launcher router installed as the [`WorkspaceHost`] root fallback:
/// the static launcher SPA ([`serve_launcher`]) plus the host-backed
/// `/api/library/*` data surface (windows, workspaces, devservers, gateways,
/// command capabilities and per-surface config). One bundle, installed on
/// both surfaces so the launcher is functional everywhere. It holds `host`
/// weakly, because the host's fallback slot owns this router: a host-backed
/// request upgrades the handle, and is answered 503 once the host is gone.
///
/// `bearer` is the per-surface launcher token: `Some` gates `/api/library/*` on
/// `Authorization: Bearer <token>` (the watch WS additionally accepts
/// `?t=<token>`); `None` leaves the data surface public (tests). The static SPA
/// shell is ALWAYS public so it can load before it holds the token -- the SPA
/// then reads `?t=` from its URL and presents it on every data call.
///
/// Add and on ask `admission` before registration or mounting, delete runs
/// `removal`, and the window feed asks `feed_gate` before each set it sends.
/// The devserver passes an admission and a feed gate its stop refuses by and
/// its forget as the removal; the desktop passes none.
pub(crate) fn installed_launcher_router(
    host: &Arc<WorkspaceHost>,
    bearer: Option<LauncherBearer>,
    serve_addr: Option<Arc<OnceLock<SocketAddr>>>,
    admission: Option<MountAdmission>,
    removal: Option<WorkspaceRemoval>,
    feed_gate: Option<WindowFeedGate>,
) -> Router {
    build_launcher_router(
        LauncherHost::Installed(Arc::downgrade(host)),
        host.has_desktop_bridge(),
        serve_addr,
        LauncherPolicy {
            bearer,
            listener_proof: None,
            local_workspaces_allowed: true,
            admission,
            removal,
            feed_gate,
        },
    )
}

/// Build a phone launcher with remote management but no local workspace surface.
pub(crate) fn installed_phone_launcher_router(
    host: &Arc<WorkspaceHost>,
    bearer: Option<LauncherBearer>,
    serve_addr: Arc<OnceLock<SocketAddr>>,
    listener_proof: Arc<[u8; 32]>,
    proof_addr: Arc<std::sync::RwLock<Option<SocketAddr>>>,
) -> Router {
    let router = build_launcher_router(
        LauncherHost::Installed(Arc::downgrade(host)),
        host.has_desktop_bridge(),
        Some(serve_addr),
        LauncherPolicy {
            bearer,
            listener_proof: Some(ListenerProof {
                key: listener_proof,
                addr: proof_addr,
            }),
            local_workspaces_allowed: false,
            admission: None,
            removal: None,
            feed_gate: None,
        },
    );
    phone_tenant_gate(router)
}

fn phone_tenant_gate(router: Router) -> Router {
    // This only shapes fallback answers for common unmounted tenant paths.
    // Mounted tenants are dispatched before this router.
    router.layer(middleware::from_fn(
        |req: Request<Body>, next: Next| async move {
            let first = req
                .uri()
                .path()
                .trim_start_matches('/')
                .split('/')
                .next()
                .unwrap_or("");
            let workspace_prefix = first.rsplit_once('-').is_some_and(|(slug, hash)| {
                !slug.is_empty()
                    && hash.len() == 8
                    && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
            let nested_api = !req.uri().path().starts_with("/api/")
                && req
                    .uri()
                    .path()
                    .split('/')
                    .skip(2)
                    .any(|segment| segment == "api" || segment == "ws");
            if first == "terminal"
                || first.starts_with("workspace-")
                || first.starts_with("control-")
                || workspace_prefix
                || nested_api
            {
                return crate::error::err(StatusCode::NOT_FOUND, "not found".into());
            }
            next.run(req).await
        },
    ))
}

/// The launcher router as a test fixture builds it: it owns `host`, so a
/// fixture may hand over its only handle.
#[cfg(test)]
pub(crate) fn launcher_router(
    host: Arc<WorkspaceHost>,
    bearer: Option<LauncherBearer>,
    serve_addr: Option<Arc<OnceLock<SocketAddr>>>,
) -> Router {
    admitting_launcher_router(host, bearer, serve_addr, None, None, None)
}

/// [`launcher_router`] with the gates of [`installed_launcher_router`].
#[cfg(test)]
fn admitting_launcher_router(
    host: Arc<WorkspaceHost>,
    bearer: Option<LauncherBearer>,
    serve_addr: Option<Arc<OnceLock<SocketAddr>>>,
    admission: Option<MountAdmission>,
    removal: Option<WorkspaceRemoval>,
    feed_gate: Option<WindowFeedGate>,
) -> Router {
    let desktop_bridge = host.has_desktop_bridge();
    build_launcher_router(
        LauncherHost::Direct(host),
        desktop_bridge,
        serve_addr,
        LauncherPolicy {
            bearer,
            listener_proof: None,
            local_workspaces_allowed: true,
            admission,
            removal,
            feed_gate,
        },
    )
}

fn build_launcher_router(
    host: LauncherHost,
    desktop_bridge: bool,
    serve_addr: Option<Arc<OnceLock<SocketAddr>>>,
    policy: LauncherPolicy,
) -> Router {
    let LauncherPolicy {
        bearer,
        listener_proof,
        local_workspaces_allowed,
        admission,
        removal,
        feed_gate,
    } = policy;
    // The launcher surface descriptor the injected meta advertises: no serve
    // address is the read-only surface; a serve address plus a desktop bridge is
    // the desktop loopback; a serve address without one is a devserver
    // (browser-managed windows), over its loopback and its tunnel alike. The
    // remote mutation handlers still gate on `serve_addr` via `require_mutable`;
    // this only shapes the meta.
    let surface = if serve_addr.is_none() {
        LauncherSurface::ReadOnly
    } else if desktop_bridge {
        LauncherSurface::Desktop
    } else {
        LauncherSurface::Devserver
    };
    let command_state = Arc::new(LibraryCommandState {
        host: host.clone(),
        bearer_required: bearer.is_some(),
        capabilities: std::sync::Mutex::new(HashMap::new()),
    });
    // Window mint is unavailable on the phone; remote view operations remain.
    let window_mint = if local_workspaces_allowed {
        Router::new().route("/api/library/windows", post(handle_create_library_window))
    } else {
        Router::new().route(
            "/api/library/windows",
            post(|| async { local_workspace_refusal() }),
        )
    };
    let window_close = if local_workspaces_allowed {
        post(handle_close_library_window)
    } else {
        post(handle_close_phone_library_window)
    };
    let windows = window_mint
        .route(
            "/api/library/windows/{window_id}",
            delete(handle_discard_library_window),
        )
        .route(
            "/api/library/windows/{window_id}/open",
            post(handle_open_library_window),
        )
        .route(
            "/api/library/windows/{window_id}/hide",
            post(handle_hide_library_window),
        )
        .route(
            "/api/library/windows/{window_id}/live-terminals",
            get(handle_library_window_live_terminals),
        )
        .route("/api/library/windows/{window_id}/close", window_close)
        .route(
            "/api/library/windows/{window_id}/native-terminal",
            post(handle_claim_native_terminal),
        )
        .route(
            "/api/library/windows/{window_id}/terminal-exit",
            post(handle_answer_native_terminal_exit),
        )
        .route(
            "/api/library/windows/{window_id}/label",
            put(handle_set_library_window_label),
        )
        // SET the server-persisted visibility (the durable source of
        // truth the desktop mirrors on connect). Distinct from /open + /hide
        // above, which dispatch a desktop-bridge op on the NATIVE window and do
        // NOT persist.
        .route(
            "/api/library/windows/{window_id}/visibility",
            post(handle_set_library_window_visibility),
        )
        // The tmux control-mode connections: the list the window feed also
        // carries, and a request of one, both the authority of the window
        // routes above, since a connection is a view over this library's
        // terminals as a window is.
        .route("/api/library/tmux", get(handle_list_tmux_connections))
        .route(
            "/api/library/tmux/{connection}/request",
            post(handle_tmux_connection_request),
        )
        // Devserver connect is a desktop-bridge dispatch (like window open/hide),
        // not registry CRUD, so it lives here on the host-stated router rather
        // than the `LauncherState` devservers block. No `require_mutable` gate:
        // a surface with no desktop bridge answers `NO_DESKTOP`/409 on its own.
        .route(
            "/api/library/devservers/{id}/connect",
            post(handle_connect_devserver),
        )
        // The connected-devserver bridge ops mirror connect: a desktop drains
        // them, a desktop-less surface answers NO_DESKTOP/409. Only the slash-free
        // devserver `{id}` is in the path; the workspace `prefix`/`path` ride the
        // JSON body (a structured prefix in a path segment is proxy-fragile).
        .route(
            "/api/library/devservers/{id}/disconnect",
            post(handle_disconnect_devserver),
        )
        .route(
            "/api/library/devservers/{id}/native-trust",
            put(handle_grant_devserver_native_trust).delete(handle_revoke_devserver_native_trust),
        )
        .route(
            "/api/library/devservers/{id}/terminal",
            post(handle_devserver_terminal),
        )
        .route(
            "/api/library/devservers/{id}/workspaces/open",
            post(handle_open_devserver_workspace),
        )
        .route(
            "/api/library/devservers/{id}/workspaces/on",
            post(handle_devserver_workspace_on),
        )
        .route(
            "/api/library/devservers/{id}/workspaces/off",
            post(handle_devserver_workspace_off),
        )
        .route(
            "/api/library/devservers/{id}/workspaces/forget",
            post(handle_forget_devserver_workspace),
        )
        // Gateway connect/disconnect are desktop-bridge dispatches like the
        // devserver ops above -- they operate live connection state, not
        // registry CRUD -- so a desktop-less surface answers NO_DESKTOP/409
        // on its own.
        .route(
            "/api/library/gateways/{id}/connect",
            post(handle_connect_gateway),
        )
        .route(
            "/api/library/gateways/{id}/disconnect",
            post(handle_disconnect_gateway),
        )
        // Key generation discovers the gateway and writes the desktop's key
        // file, so it is a bridge op too.
        .route(
            "/api/library/gateways/{id}/wireguard-key",
            post(handle_generate_gateway_wireguard_key),
        )
        // Native folder picker -- another desktop-bridge dispatch (the launcher's
        // New-Workspace "Browse…"), so it sits with the other bridge ops.
        .route("/api/library/fs/pick-folder", post(handle_pick_folder))
        .with_state(host.clone());
    let windows = if local_workspaces_allowed {
        windows.merge(tunnel_legs().with_state(host.clone()))
    } else {
        windows
    };
    // The window set's two reads, the list and the feed, with the surface's
    // gate beside the host.
    let window_feed = Router::new()
        .route("/api/library/windows", get(handle_list_library_windows))
        .route(
            "/api/library/windows/watch",
            get(handle_watch_library_windows),
        )
        .with_state(Arc::new(WindowFeed {
            host: host.clone(),
            gate: feed_gate,
        }));
    // The workspace, config, gateway and devserver routes share one state.
    let launcher_state = Arc::new(LauncherState {
        host: host.clone(),
        serve_addr,
        local_workspaces_allowed,
        admission,
        removal,
    });
    // Workspaces: list always; mutation refuses on read-only and phone hosts.
    let workspaces = Router::new()
        .route(
            "/api/library/workspaces",
            get(handle_list_workspaces).post(handle_add_workspace),
        )
        .route("/api/library/workspaces/{id}/on", post(handle_workspace_on))
        .route(
            "/api/library/workspaces/{id}/off",
            post(handle_workspace_off),
        )
        .route(
            "/api/library/workspaces/{id}",
            delete(handle_remove_workspace),
        )
        .with_state(launcher_state.clone());
    // Library config: this library's own pane-highlight colour. GET + PUT on
    // EVERY surface (a no-store surface reports `null` = default accent / 404s the
    // PUT): a library's colour belongs to that library, set from a pane's
    // focus-border menu on its own serving host -- a devserver window sets ITS
    // devserver's colour. The bearer gate is the auth (no `require_mutable`: it
    // mutates the surface's own library, not someone else's).
    let config = Router::new()
        .route(
            "/api/library/local-color",
            get(handle_get_local_color).put(handle_set_local_color),
        )
        .route(
            "/api/library/local-color/watch",
            get(handle_watch_local_color),
        )
        .route(
            "/api/library/local-theme",
            get(handle_get_local_theme).put(handle_set_local_theme),
        )
        .route(
            "/api/library/local-theme/watch",
            get(handle_watch_local_theme),
        )
        // Before the gate, so the bearer check answers a wrong method first.
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .with_state(launcher_state.clone());
    // A workspace mints one short-lived, live-window-bound capability with its
    // own tenant token. Uses are authenticated by the opaque capability itself,
    // so the browser can navigate a popup through the launch redirect without
    // putting a full tenant or launcher bearer in the source page.
    let command_mint = Router::new()
        .route(
            "/api/library/command-capabilities",
            post(handle_mint_library_command_capability),
        )
        // Before the layers, so the 405 carries the capability headers and the
        // bearer check answers a wrong method first.
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .route_layer(middleware::from_fn(command_capability_response_headers))
        .with_state(command_state.clone());
    let command_mint = if let Some(surface_token) = bearer.clone() {
        let host = host.clone();
        command_mint.route_layer(middleware::from_fn(move |req, next| {
            let token = surface_token.clone();
            let host = host.clone();
            async move { require_surface_bearer(token, host, req, next).await }
        }))
    } else {
        command_mint
    };
    let command_uses = Router::new()
        .route(
            "/api/library/command-capabilities/{capability}",
            get(handle_library_command_snapshot),
        )
        .route(
            "/api/library/command-capabilities/{capability}/actions",
            post(handle_library_command_action),
        )
        .route(
            "/api/library/command-capabilities/{capability}/windows/{window_id}/launch",
            get(handle_library_command_launch),
        )
        .route(
            "/api/library/command-capabilities/{capability}/windows/{window_id}/live-terminals",
            get(handle_library_command_live_terminals),
        )
        // Before the layer, so the 405 carries the capability headers.
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .route_layer(middleware::from_fn(command_capability_response_headers))
        .with_state(command_state);
    // Gateways: list on BOTH surfaces (a registry-less surface returns
    // empty); add/update/remove gated mutable (403 read-only, 404 no
    // registry) inside the handlers, same as the devserver block below.
    let gateways = Router::new()
        .route(
            "/api/library/gateways",
            get(handle_list_gateways).post(handle_add_gateway),
        )
        .route(
            "/api/library/gateways/{id}",
            put(handle_update_gateway).delete(handle_remove_gateway),
        )
        .with_state(launcher_state.clone());
    // Devservers: list on BOTH surfaces (a registry-less surface returns empty);
    // add/update/remove gated mutable (403 read-only, 404 no registry) inside the
    // handlers, same as workspaces.
    let devservers = Router::new()
        .route(
            "/api/library/devservers",
            get(handle_list_devservers).post(handle_add_devserver),
        )
        .route(
            "/api/library/devservers/{id}",
            put(handle_update_devserver).delete(handle_remove_devserver),
        )
        .with_state(launcher_state);
    // The launcher-management routes (windows / workspaces / devservers) stay
    // gated on the launcher token. The local-color (`config`) routes set the
    // surface's OWN cosmetic colour from a pane menu, called by whatever window
    // is open -- which carries a per-TENANT token, not the launcher token -- so
    // they get a relaxed SURFACE gate (launcher OR any valid tenant token): a
    // launcher-only gate would 401 every window's colour GET/PUT/watch.
    // The 405 goes on before the gate, so the bearer check answers a wrong
    // method first. The tunnel legs took theirs inside their own gate.
    // The list's router goes first, so that its GET stays the first method
    // of the path it shares with the mint, as when one route held both.
    let launcher_api = window_feed
        .route("/api/metrics", get(crate::routes::metrics::api_metrics))
        .merge(windows)
        .merge(workspaces)
        .merge(gateways)
        .merge(devservers)
        .method_not_allowed_fallback(crate::error::method_not_allowed);
    let (launcher_api, config) = match bearer {
        Some(token) => {
            let launcher_token = token.clone();
            let surface_token = token;
            let launcher_api = launcher_api.route_layer(middleware::from_fn(move |req, next| {
                let token = launcher_token.clone();
                async move { require_launcher_bearer(token, req, next).await }
            }));
            let config = config.route_layer(middleware::from_fn(move |req, next| {
                let token = surface_token.clone();
                let host = host.clone();
                async move { require_surface_bearer(token, host, req, next).await }
            }));
            (launcher_api, config)
        }
        None => (launcher_api, config),
    };
    let api = launcher_api
        .merge(config)
        .merge(command_mint)
        .merge(command_uses);
    // The static SPA shell is ALWAYS public (loads before it holds the token) and
    // carries the surface hint so the SPA hides mutation controls on a read-only
    // surface rather than showing buttons that 403. The hint is the router's own
    // for every caller: the gateway admits only the owner and a grantee to a
    // devserver session, and a grant carries the owner's authority.
    let app = Router::new().merge(api);
    let app = if let Some(ListenerProof {
        key,
        addr: proof_addr,
    }) = listener_proof
    {
        app.route(
            "/_chan/mobile/listener-proof",
            post(move |req: Request<Body>| {
                let key = Arc::clone(&key);
                let proof_addr = proof_addr.clone();
                async move {
                    let (Some(ConnectInfo(crate::metrics::MeteredPeerAddr(peer))), Some(local)) = (req.extensions().get::<ConnectInfo<crate::metrics::MeteredPeerAddr>>(), *proof_addr.read().unwrap()) else {
                        return crate::error::err(StatusCode::SERVICE_UNAVAILABLE, "listener proof transport is unavailable".into());
                    };
                    let peer = *peer;
                    let Ok(nonce) = axum::body::to_bytes(req.into_body(), 32).await else {
                        return crate::error::err(StatusCode::BAD_REQUEST, "listener proof request is invalid".into());
                    };
                    let Ok(nonce) = <[u8; 32]>::try_from(nonce.as_ref()) else {
                        return (StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({"error":"listener proof nonce must be 32 bytes"}))).into_response();
                    };
                    (
                        [(header::CONTENT_TYPE, "application/octet-stream")],
                        launcher_listener_proof_mac(&key, &nonce, peer, local).to_vec(),
                    )
                        .into_response()
                }
            }),
        )
    } else {
        app
    };
    let app = app.fallback(move |req: Request<Body>| async move {
        if local_workspaces_allowed {
            serve_launcher(req.uri().clone(), surface).await
        } else {
            serve_phone_launcher(req.uri().clone(), surface).await
        }
    });
    #[cfg(test)]
    let app = crate::refusal_check::check(app);
    app
}

/// Dedicated identity MAC for the mobile loopback listener. This key is
/// independent of the launcher bearer and a probe chooses a fresh nonce.
pub fn launcher_listener_proof_mac(
    key: &[u8; 32],
    nonce: &[u8; 32],
    peer: SocketAddr,
    local: SocketAddr,
) -> [u8; 32] {
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).expect("fixed HMAC key size");
    mac.update(b"chan-mobile-listener-v1\0");
    mac.update(nonce);
    mac.update(peer.to_string().as_bytes());
    mac.update(b"\0");
    mac.update(local.to_string().as_bytes());
    mac.finalize().into_bytes().into()
}

/// Gate `/api/library/*` on the surface's launcher token. Tunnel-origin
/// requests already passed the gateway's `__Host-devserver_gate` check and arrive with
/// client credentials stripped, so they bypass this local bearer; the
/// reverse-tunnel legs, the only launcher routes that tell the owner from a
/// grantee, are guarded separately by [`require_owner_app`].
/// Other requests accept the token in the `Authorization: Bearer` header on
/// every route, and additionally as the `?t=` query param on watch WebSockets
/// (a browser WS can't header). The comparison is constant-time so a wrong token
/// leaks no position info.
async fn require_launcher_bearer(
    token: LauncherBearer,
    req: Request<Body>,
    next: Next,
) -> Response {
    if req.extensions().get::<crate::TunnelOrigin>().is_some() {
        return next.run(req).await;
    }
    let header_token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let path = req.uri().path();
    let query_token = (path == WATCH_WS_PATH
        || path == LOCAL_COLOR_WATCH_WS_PATH
        || path == LOCAL_THEME_WATCH_WS_PATH
        // The tunnel WS legs are desktop-dialed; a WebSocket client cannot
        // always set the header, so they get the same `?t=` allowance.
        || path == chan_revtunnel::wire::CONTROL_PATH
        || path == chan_revtunnel::wire::CONN_PATH)
        .then(|| req.uri().query().and_then(query_bearer))
        .flatten();
    // Read the shared cell in a block so the guard drops before the await.
    let authorized = {
        let expected = token.read().unwrap_or_else(|e| e.into_inner());
        let expected = expected.as_bytes();
        header_token.is_some_and(|t| bytes_eq(t.as_bytes(), expected))
            || query_token.is_some_and(|t| bytes_eq(t.as_bytes(), expected))
    };
    if authorized {
        next.run(req).await
    } else {
        crate::error::err(
            StatusCode::UNAUTHORIZED,
            "missing or invalid launcher bearer token".into(),
        )
    }
}

/// Gate the local-color (`config`) sub-router on ANY valid SURFACE token: the
/// launcher token OR a live per-tenant/window token this host serves. Unlike
/// [`require_launcher_bearer`] (launcher-MANAGEMENT routes), the local-color
/// routes set the surface's OWN cosmetic library colour from a pane's
/// focus-border menu -- and a window is served with its per-TENANT token, not the
/// launcher token (`desktop/src-tauri/src/serve.rs` `?t={record.token}`). A
/// launcher-only gate therefore hard-401s every real window's GET/PUT/watch, so
/// the colour never persists and a fresh window seeds blue. Tunnel-origin
/// requests already passed the gateway auth boundary and carry no client
/// credentials, so they are admitted here too. Accepts the same `Bearer` header
/// and watch-WS `?t=` forms; comparisons are constant-time. A shared
/// chan-server route, so this admits BOTH local and devserver windows in one
/// place.
async fn require_surface_bearer(
    launcher_token: LauncherBearer,
    host: LauncherHost,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(host) = host.upgrade() else {
        return stopped_host();
    };
    if req.extensions().get::<crate::TunnelOrigin>().is_some() {
        return next.run(req).await;
    }
    let header_token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let path = req.uri().path();
    let query_token = (path == WATCH_WS_PATH
        || path == LOCAL_COLOR_WATCH_WS_PATH
        || path == LOCAL_THEME_WATCH_WS_PATH)
        .then(|| req.uri().query().and_then(query_bearer))
        .flatten();
    // A token is valid for this surface if it is the launcher token OR any live
    // tenant token this host serves (the window's own `?t=`/Bearer token).
    // The launcher cell is read in a block so the guard drops before the await.
    let authorized = {
        let launcher = launcher_token.read().unwrap_or_else(|e| e.into_inner());
        let valid = |t: &str| {
            bytes_eq(t.as_bytes(), launcher.as_bytes())
                || host.any_tenant_token(|tok| bytes_eq(tok.as_bytes(), t.as_bytes()))
        };
        header_token.is_some_and(valid) || query_token.is_some_and(valid)
    };
    if authorized {
        next.run(req).await
    } else {
        crate::error::err(
            StatusCode::UNAUTHORIZED,
            "missing or invalid surface bearer token".into(),
        )
    }
}

// ---------------------------------------------------------------------------
// Scoped command capability (workspace/terminal -> invoking library only).
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct MintLibraryCommandCapability {
    window_id: String,
    tenant_prefix: String,
}

#[derive(Serialize)]
struct MintedLibraryCommandCapability {
    token: String,
    expires_in_seconds: u64,
}

#[derive(Serialize)]
struct ScopedLibraryWindow {
    window_id: String,
    kind: WindowKind,
    title: String,
    ordinal: u32,
    label: String,
    workspace_path: Option<String>,
    connected: bool,
    /// The record's holders, as the record carries them: omitted where the
    /// record has none to give, a row a connected devserver's feed
    /// contributed from a server that does not count them.
    #[serde(skip_serializing_if = "Option::is_none")]
    holders: Option<Vec<String>>,
    hidden: bool,
    control: bool,
    /// The mark of a window of a tmux control-mode connection (its
    /// connection, and whether this is the control window), never saved
    /// while it stands. `null` on a plain row rather than omitted, for the
    /// same reason as `origin`.
    tmux: Option<TmuxWindowMark>,
    /// The surface that minted the record, in the record's own wire tags.
    /// Never omitted, unlike the full record's, which leaves a native origin
    /// off the wire: a client reads a row without the member as one from a
    /// server that does not send it, so a native row has to say so.
    origin: WindowOrigin,
    /// Whether this row is one this host's window registry holds. The
    /// visibility and close actions act on that registry alone, so a row
    /// that a connected devserver's feed contributed under this library's id
    /// reads `false`, whatever window id it carries.
    managed: bool,
    launch_path: String,
}

#[derive(Serialize)]
struct ScopedLibrarySnapshot {
    library_id: String,
    windows: Vec<ScopedLibraryWindow>,
    workspaces: Vec<LauncherWorkspace>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ScopedLibraryAction {
    NewTerminal,
    NewWorkspaceWindow { workspace_id: String },
    SetWindowVisibility { window_id: String, hidden: bool },
    CloseWindow { window_id: String },
}

#[derive(Serialize)]
struct ScopedLibraryActionResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<ScopedLibraryWindow>,
}

fn command_capability_error(status: StatusCode, message: &'static str) -> Response {
    crate::error::err(status, message.into())
}

async fn command_capability_response_headers(req: Request<Body>, next: Next) -> Response {
    let mut response = next.run(req).await;
    // Capability paths are bearer credentials. Keep them out of caches and out
    // of the Referer header when the launch redirect enters a tenant URL.
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, private"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

fn resolve_command_capability(
    state: &LibraryCommandState,
    host: &WorkspaceHost,
    token: &str,
) -> Result<LibraryCommandCapability, (StatusCode, &'static str)> {
    let now = Instant::now();
    let mut capabilities = state
        .capabilities
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    capabilities.retain(|_, capability| capability.expires_at > now);
    let Some(capability) = capabilities.get(token).cloned() else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "invalid or expired library command capability",
        ));
    };
    if !host.tenant_has_live_window(&capability.tenant_prefix, &capability.window_id) {
        capabilities.remove(token);
        return Err((StatusCode::GONE, "the invoking window is no longer live"));
    }
    if let Some(live) = capabilities.get_mut(token) {
        live.expires_at = now + COMMAND_CAPABILITY_TTL;
    }
    Ok(capability)
}

fn scoped_launch_path(capability: &str, window_id: &str) -> String {
    format!(
        "/api/library/command-capabilities/{}/windows/{}/launch",
        url::form_urlencoded::byte_serialize(capability.as_bytes()).collect::<String>(),
        url::form_urlencoded::byte_serialize(window_id.as_bytes()).collect::<String>(),
    )
}

fn scoped_window(
    capability: &LibraryCommandCapability,
    record: WindowRecord,
    managed: bool,
) -> ScopedLibraryWindow {
    ScopedLibraryWindow {
        launch_path: scoped_launch_path(&capability.token, &record.window_id),
        window_id: record.window_id,
        kind: record.kind,
        title: record.title,
        ordinal: record.ordinal,
        label: record.label,
        workspace_path: record.workspace_path,
        connected: record.connected,
        holders: record.holders,
        hidden: record.hidden,
        control: record.control,
        tmux: record.tmux,
        origin: record.origin,
        managed,
    }
}

fn scoped_local_windows(
    host: &WorkspaceHost,
    capability: &LibraryCommandCapability,
) -> Vec<ScopedLibraryWindow> {
    let library_id = host.library_id();
    // One read of the window set, in its two parts: a row of the first is
    // one this host's registry holds, and a row of the second came from a
    // connected devserver's feed.
    let (held, fed) = host.window_records_by_source();
    let mut rows: Vec<_> = held
        .into_iter()
        .map(|record| (record, true))
        .chain(fed.into_iter().map(|record| (record, false)))
        .filter(|(record, _)| record.library_id == library_id)
        .map(|(record, managed)| scoped_window(capability, record, managed))
        .collect();
    rows.sort_by(|a, b| {
        // The registry's display order (control first, then Terminal before
        // Workspace), re-derived from the wire fields because the scoped row
        // forces the capability's own window ahead of it.
        let kind_rank = |row: &ScopedLibraryWindow| {
            if row.control {
                return 0;
            }
            match row.kind {
                WindowKind::Terminal => 1,
                WindowKind::Workspace => 2,
            }
        };
        (a.window_id != capability.window_id)
            .cmp(&(b.window_id != capability.window_id))
            .then_with(|| kind_rank(a).cmp(&kind_rank(b)))
            .then_with(|| a.ordinal.cmp(&b.ordinal))
            .then_with(|| a.window_id.cmp(&b.window_id))
    });
    rows
}

/// The local library's launcher rows: one per registered workspace (the set
/// `chan list` shows, read live from the host library, the source of truth),
/// each stamped with its live serve state and sorted by id for a stable list.
/// `GET /api/library/workspaces` returns these and then appends connected
/// devservers' rows; the scoped library snapshot's `workspaces` field carries
/// them without feed rows.
fn scoped_local_workspaces(host: &WorkspaceHost) -> Vec<LauncherWorkspace> {
    let library_id = host.library_id().to_string();
    let mut rows: Vec<_> = host
        .library()
        .list_workspaces()
        .into_iter()
        .filter_map(|workspace| {
            let workspace_id = registered_workspace_prefix(&workspace.root_path)
                .ok()?
                .trim_start_matches('/')
                .to_string();
            Some(local_launcher_row(
                host,
                &library_id,
                workspace_id,
                &workspace,
            ))
        })
        .collect();
    rows.sort_by(|a, b| a.workspace_id.cmp(&b.workspace_id));
    rows
}

/// One local workspace's launcher row, as every local surface answers it.
///
/// The list route, `add` and `on` all build their row here, so the three cannot
/// disagree about the same workspace: `status` and `error` come from
/// [`WorkspaceHost::registered_workspace_status`] rather than from what the
/// caller just did, so a mounted tenant whose root is unreachable, gone or
/// replaced reads `unavailable` with its reason instead of `running`. The row
/// is built from what the registry stores, so listing every workspace resolves
/// no workspace root, a root another process holds included. `on` is the live
/// mounted bool; `status` carries the richer `starting`/`error`/`unavailable`
/// the bool cannot express.
fn local_launcher_row(
    host: &WorkspaceHost,
    library_id: &str,
    workspace_id: String,
    registered: &KnownWorkspace,
) -> LauncherWorkspace {
    let root = &registered.root_path;
    let (status, error) = host.registered_workspace_status(registered);
    LauncherWorkspace {
        path: root.to_string_lossy().into_owned(),
        label: registered
            .display_name
            .clone()
            .unwrap_or_else(|| workspace_label(root)),
        on: launcher_row_on(status),
        status,
        error,
        // Local rows: no devserver, prefix == workspace_id (the slash-free
        // slug); on/off/remove route by workspace_id. Carry this host's library
        // id so the launcher groups a headless devserver's own windows
        // (`lib-<hex>`) under Local machine, not the orphan bucket.
        library_id: Some(library_id.to_string()),
        devserver_id: None,
        prefix: workspace_id.clone(),
        workspace_id,
    }
}

async fn handle_mint_library_command_capability(
    Host(host): Host,
    State(state): State<Arc<LibraryCommandState>>,
    origin: Option<Extension<crate::TunnelOrigin>>,
    headers: HeaderMap,
    Json(request): Json<MintLibraryCommandCapability>,
) -> Response {
    if request.window_id.is_empty()
        || request.window_id.len() > 256
        || request.tenant_prefix.len() > 512
    {
        return command_capability_error(StatusCode::BAD_REQUEST, "invalid invoking window");
    }
    let authorized = if origin.is_some() {
        host.tenant_has_live_window(&request.tenant_prefix, &request.window_id)
    } else if state.bearer_required {
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        presented.is_some_and(|presented| {
            host.tenant_token_has_live_window(
                &request.tenant_prefix,
                &request.window_id,
                |expected| bytes_eq(expected.as_bytes(), presented.as_bytes()),
            )
        })
    } else {
        host.tenant_has_live_window(&request.tenant_prefix, &request.window_id)
    };
    if !authorized {
        return command_capability_error(
            StatusCode::FORBIDDEN,
            "the tenant token does not own that live window",
        );
    }

    let token = crate::auth::random_token();
    let capability = LibraryCommandCapability {
        token: token.clone(),
        window_id: request.window_id,
        tenant_prefix: request.tenant_prefix,
        expires_at: Instant::now() + COMMAND_CAPABILITY_TTL,
    };
    let mut capabilities = state
        .capabilities
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    capabilities.retain(|_, live| {
        live.expires_at > Instant::now()
            && !(live.window_id == capability.window_id
                && live.tenant_prefix == capability.tenant_prefix)
    });
    capabilities.insert(token.clone(), capability);
    Json(MintedLibraryCommandCapability {
        token,
        expires_in_seconds: COMMAND_CAPABILITY_TTL.as_secs(),
    })
    .into_response()
}

async fn handle_library_command_snapshot(
    Host(host): Host,
    State(state): State<Arc<LibraryCommandState>>,
    AxumPath(capability): AxumPath<String>,
) -> Response {
    let capability = match resolve_command_capability(&state, &host, &capability) {
        Ok(capability) => capability,
        Err((status, message)) => return command_capability_error(status, message),
    };
    Json(ScopedLibrarySnapshot {
        library_id: host.library_id().to_string(),
        windows: scoped_local_windows(&host, &capability),
        workspaces: scoped_local_workspaces(&host),
    })
    .into_response()
}

async fn handle_library_command_action(
    Host(host): Host,
    State(state): State<Arc<LibraryCommandState>>,
    AxumPath(capability): AxumPath<String>,
    Json(action): Json<ScopedLibraryAction>,
) -> Response {
    let capability = match resolve_command_capability(&state, &host, &capability) {
        Ok(capability) => capability,
        Err((status, message)) => return command_capability_error(status, message),
    };
    let record = match action {
        ScopedLibraryAction::NewTerminal => {
            host.mint_window_with_origin(WindowKind::Terminal, None, WindowOrigin::Browser)
        }
        ScopedLibraryAction::NewWorkspaceWindow { workspace_id } => {
            let Some((_, root)) = resolve_workspace(&host, &workspace_id) else {
                return crate::error::err(StatusCode::NOT_FOUND, "workspace not found".into());
            };
            if host.canonical_root_status(&root).0 != WorkspaceStatus::Running {
                return command_capability_error(StatusCode::CONFLICT, "workspace is not running");
            }
            host.mint_workspace_window(&root, WindowOrigin::Browser)
        }
        ScopedLibraryAction::SetWindowVisibility { window_id, hidden } => {
            let Some(record) = host.assemble_window_records().into_iter().find(|record| {
                record.library_id == host.library_id() && record.window_id == window_id
            }) else {
                return crate::error::err(StatusCode::NOT_FOUND, "window not found".into());
            };
            if record.control {
                return command_capability_error(
                    StatusCode::FORBIDDEN,
                    "control terminals are not managed by a browser capability",
                );
            }
            return match host.set_window_hidden(&window_id, hidden) {
                Ok(true) => StatusCode::NO_CONTENT.into_response(),
                Ok(false) => crate::error::err(StatusCode::NOT_FOUND, "window not found".into()),
                Err(error) => {
                    crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
                }
            };
        }
        ScopedLibraryAction::CloseWindow { window_id } => {
            let Some(record) = host.assemble_window_records().into_iter().find(|record| {
                record.library_id == host.library_id() && record.window_id == window_id
            }) else {
                return crate::error::err(StatusCode::NOT_FOUND, "window not found".into());
            };
            if record.control {
                return command_capability_error(
                    StatusCode::FORBIDDEN,
                    "control terminals are not managed by a browser capability",
                );
            }
            return match host.discard_window(&window_id) {
                Ok(true) => StatusCode::NO_CONTENT.into_response(),
                Ok(false) => crate::error::err(StatusCode::NOT_FOUND, "window not found".into()),
                Err(error) => {
                    crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
                }
            };
        }
    };
    match record {
        // Both actions that answer a window mint it in this host's registry.
        Ok(record) => Json(ScopedLibraryActionResult {
            window: Some(scoped_window(&capability, record, true)),
        })
        .into_response(),
        Err(error) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `GET /api/library/command-capabilities/{capability}/windows/{window_id}/live-terminals`:
/// how many live terminal sessions one window of the capability's own library
/// owns, so a browser close confirmation can name the number instead of warning
/// in general terms. The figure is the host-wide one
/// [`handle_library_window_live_terminals`] and the `cs window rm` guard read,
/// so every surface states the same one.
///
/// The window rule is [`ScopedLibraryAction::CloseWindow`]'s rather than
/// [`handle_library_command_launch`]'s: this library, and not a control
/// terminal. A capability may therefore ask only about windows it may also
/// discard, and reading a count is less than discarding. Any other window is
/// 404, so the `None` count that route answers for a connected devserver's feed
/// row never arises here.
async fn handle_library_command_live_terminals(
    Host(host): Host,
    State(state): State<Arc<LibraryCommandState>>,
    AxumPath((capability, window_id)): AxumPath<(String, String)>,
) -> Response {
    // The capability is the whole credential; nothing below reads its fields.
    if let Err((status, message)) = resolve_command_capability(&state, &host, &capability) {
        return command_capability_error(status, message);
    }
    let Some(record) = host
        .assemble_window_records()
        .into_iter()
        .find(|record| record.library_id == host.library_id() && record.window_id == window_id)
    else {
        return crate::error::err(StatusCode::NOT_FOUND, "window not found".into());
    };
    if record.control {
        return command_capability_error(
            StatusCode::FORBIDDEN,
            "control terminals are not managed by a browser capability",
        );
    }
    Json(LibraryWindowLiveTerminals {
        count: Some(host.live_terminal_count(&window_id)),
    })
    .into_response()
}

/// `GET /api/library/command-capabilities/{capability}/windows/{window_id}/launch`:
/// redirect to the page of one window of the capability's own library, on
/// the tenant that serves it. A well-formed `h` in this route's own query,
/// the holder the opener asks the page to be (`ws::holder_tag`), is copied
/// into the tenant URL, where the page reads it and tags its socket; any
/// other `h` is left out and the redirect is made all the same.
async fn handle_library_command_launch(
    Host(host): Host,
    State(state): State<Arc<LibraryCommandState>>,
    AxumPath((capability, window_id)): AxumPath<(String, String)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    // Resolving the capability is the gate: an unknown or dead one is refused
    // here. The launch URL is built from the path's window id and its record,
    // not from the resolved value.
    let _capability = match resolve_command_capability(&state, &host, &capability) {
        Ok(capability) => capability,
        Err((status, message)) => return command_capability_error(status, message),
    };
    let Some(record) = host
        .assemble_window_records()
        .into_iter()
        .find(|record| record.library_id == host.library_id() && record.window_id == window_id)
    else {
        return crate::error::err(StatusCode::NOT_FOUND, "window not found".into());
    };
    if record.token.is_empty() {
        return command_capability_error(StatusCode::CONFLICT, "window tenant is not running");
    }
    let prefix = record.prefix.trim_end_matches('/');
    let path = if prefix.is_empty() {
        "/index.html".to_string()
    } else {
        format!("{prefix}/index.html")
    };
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("t", &record.token);
    query.append_pair("w", &record.window_id);
    query.append_pair("lib", host.library_id());
    if record.kind == WindowKind::Terminal {
        query.append_pair("kind", "terminal");
    }
    // A window minted with its content parked for its first socket (a routed
    // open's, a tmux window's tabs) seeds no default terminal, as the desktop
    // tells the windows it opens.
    if host.is_routed_mint(&record.window_id) || record.tmux.is_some() {
        query.append_pair("seed", "0");
    }
    if let Some(holder) = super::ws::holder_tag(raw_query.as_deref()) {
        query.append_pair("h", &holder);
    }
    let target = format!("{path}?{}", query.finish());
    Redirect::temporary(&target).into_response()
}

/// The desktop-dialed reverse-tunnel legs (`cs tunnel`), and the plain
/// request that reads a tunnel's state, behind their own owner gate. They
/// live under `/api/library/*` because `/api/devserver/*` is 404'd on the
/// gateway's public wildcard; handlers and the three-leg contract are
/// documented in `routes::tunnel`.
fn tunnel_legs() -> Router<LauncherHost> {
    Router::new()
        .route(
            chan_revtunnel::wire::CONTROL_PATH,
            get(super::tunnel::handle_tunnel_control),
        )
        .route(
            chan_revtunnel::wire::CONN_PATH,
            get(super::tunnel::handle_tunnel_conn),
        )
        .route(
            chan_revtunnel::wire::STATE_PATH,
            get(super::tunnel::handle_tunnel_state),
        )
        // Before the gate, so the owner check answers a wrong method first.
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .route_layer(middleware::from_fn(require_owner_app))
}

/// Restrict the tunnel legs to the devserver owner's apps: the desktop app
/// and the phone apps, each of which binds a tunnel's listener on the
/// owner's own device.
///
/// A grant is all-or-nothing over the devserver, and these are the only
/// launcher routes a grantee does not share with the owner. This gate
/// classifies each tunnel leg; it does not govern the window-addressed trigger.
/// A grantee's shell can address that trigger to a window the owner's desktop
/// or phone app holds, which then dials with its owner session.
///
/// The gateway assertion must name the owner on a desktop or phone session. A
/// grantee's session on any client, the owner's browser session, and an
/// unknown client are refused from attaching legs. The native client and a
/// main-frame script at the tenant origin present the same admitted session
/// because each app installs its session cookies in its webview store; this
/// gate does not distinguish them. An extension frame's opaque Origin fails the gateway's
/// exact-Origin check first. Local (non-tunnel) requests are unaffected: the
/// launcher bearer already gates those.
async fn require_owner_app(req: Request<Body>, next: Next) -> Response {
    if let Some(origin) = req.extensions().get::<crate::TunnelOrigin>() {
        if !origin.owner_app() {
            tracing::warn!(
                sub = %origin.caller.sub,
                owner = origin.owner(),
                client = %origin.caller.client,
                path = %req.uri().path(),
                "reverse tunnel leg refused: not the owner's desktop or phone app",
            );
            return crate::error::err(
                StatusCode::FORBIDDEN,
                "reverse tunnels are not available for this gateway role".into(),
            );
        }
    }
    next.run(req).await
}

/// The `t` bearer from a URL query string (`...?t=<token>`), for the watch WS
/// where the browser cannot set the `Authorization` header.
fn query_bearer(query: &str) -> Option<&str> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "t").then_some(value)
    })
}

/// `GET /api/library/windows`: the full library window set every client
/// reconciles to. A thin wrapper over the host's shared `assemble_window_records`,
/// which the desktop watcher and `cs window list` also call in-process, so every
/// client reads one assembly with no divergence.
///
/// A surface that publishes no window set answers 503 with its gate's
/// sentence ([`WindowFeedGate`]). The gate is read before the set is
/// assembled and again after it, as the feed reads it, so neither a set a
/// start had still to complete nor one a stop's drain shortened is answered.
async fn handle_list_library_windows(
    Host(host): Host,
    State(feed): State<Arc<WindowFeed>>,
) -> Response {
    // Read first, ahead of the test seam and the assembly: a start that
    // settles after this read does not admit the set assembled since.
    if let Some(refusal) = feed.refusal() {
        return refusal.response();
    }
    #[cfg(test)]
    window_feed_probe::run(&host, window_feed_probe::Point::BeforeAssembly);
    let windows = host.assemble_window_records();
    #[cfg(test)]
    window_feed_probe::run(&host, window_feed_probe::Point::AfterAssembly);
    // Read again here, after the last read of the tenant map above.
    if let Some(refusal) = feed.refusal() {
        return refusal.response();
    }
    Json(windows).into_response()
}

/// `GET /api/library/windows/watch`: a WebSocket that pushes the full window set
/// on connect and again on every change, so a client reconciles its surface to
/// the live library state without polling. Bearer-gated by
/// [`require_launcher_bearer`]; a browser WebSocket cannot send the
/// `Authorization` header, so it presents the bearer in the `?t=` query param,
/// while `cs` and the desktop use the header. A client's `{"type":"ping"}`
/// text frame is answered with `{"type":"pong"}` on the same socket.
///
/// A surface that publishes no window set answers 503 with its gate's
/// sentence and upgrades nothing ([`WindowFeedGate`]).
async fn handle_watch_library_windows(
    Host(host): Host,
    State(feed): State<Arc<WindowFeed>>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(refusal) = feed.refusal() {
        return refusal.response();
    }
    ws.on_upgrade(move |socket| watch_library_windows(socket, host, feed))
}

/// Push a fresh window-set snapshot on connect and on every change. Sending the
/// whole set rather than a delta keeps the client's reconcile idempotent: a
/// dropped frame self-heals on the next push. The change waiter is armed
/// (`enable`d) BEFORE each snapshot so a change that lands between the snapshot
/// and the await is never missed. The loop ends when the client disconnects,
/// or when the surface publishes no window set.
///
/// While it waits for a change the feed answers each client `ping` with a
/// `pong` ([`WindowFeedClientFrame`]) and keeps waiting, so a ping sends no
/// set. Any other client frame ends the wait as a change does. The gate is
/// read before each pong too, and a ping a stopping surface reads ends the
/// socket in place of its pong.
///
/// The surface's gate is read at the head of each turn, before the set is
/// assembled: a turn that begins while the surface is still starting sends
/// nothing, whatever the start does while the set is assembled. A feed is
/// admitted only by a surface whose start has settled, so in practice that
/// read refuses for a stop.
///
/// It is read again after the last read of the host's tenant map
/// that the frame holds, the leaders' included, and before the frame is
/// sent. A stopping surface marks its stop and then takes that map's write
/// guard to drain it; a row that shows a drained tenant was read under the
/// map's read guard after that write, so the gate read after it sees the
/// mark, and the frame is not sent. A frame sent with the gate open holds
/// no such row. A gate read before those reads would not do: the stop and
/// its drain can land between it and them. On a stop the socket is dropped
/// with no frame of its own, in place of the frame and never after it, so
/// the client sees a stream that ended, as it does when the surface's
/// process is killed, and keeps the last set it was sent.
async fn watch_library_windows(
    mut socket: WebSocket,
    host: Arc<WorkspaceHost>,
    feed: Arc<WindowFeed>,
) {
    let host = &host;
    let notify: Arc<Notify> = host.library_change_notify();
    let changed = notify.notified();
    tokio::pin!(changed);
    'feed: loop {
        // Arm the change waiter BEFORE the snapshot. A `Notified` records the
        // `notify_waiters` count when it is created, so creating and `enable`-ing
        // it before the snapshot guarantees a change during the snapshot or the
        // `send().await` advances that count and wakes the `select!` below,
        // rather than being read into a snapshot the waiter was armed after. The
        // explicit `enable` also keeps this consumer's ordering identical to the
        // desktop's local watcher.
        changed.as_mut().enable();
        // Read first, ahead of the test seam and the assembly.
        if feed.refusal().is_some() {
            break; // the surface publishes no set: none is assembled
        }
        #[cfg(test)]
        window_feed_probe::run(host, window_feed_probe::Point::BeforeAssembly);
        let set = WindowSet {
            windows: host.assemble_window_records(),
            // Per-tenant leaders so a launcher gates leader-only affordances; the
            // registry change bridge nudges this same feed on a leader change.
            leaders: host.tenant_leaders(),
            // The live tmux connections, for the launcher's card per
            // connection; the registry fires the same feed on each change.
            tmux_connections: host.tmux_connections(),
        };
        #[cfg(test)]
        window_feed_probe::run(host, window_feed_probe::Point::AfterAssembly);
        // Read again here, after the last read of the tenant map above: a
        // stop that landed since the turn's first read is seen.
        if feed.refusal().is_some() {
            break; // the surface is stopping: this set is not sent
        }
        let frame = match serde_json::to_string(&set) {
            Ok(frame) => frame,
            Err(_) => break,
        };
        if socket.send(Message::text(frame)).await.is_err() {
            break; // the client is gone
        }
        // Wait for the change that ends this turn. A ping is answered and
        // the wait goes on, so the feed sends the same sets in the same order
        // whether or not its client pings.
        loop {
            tokio::select! {
                _ = changed.as_mut() => {
                    // A window-set change woke us: drop the consumed waiter and
                    // re-arm a fresh one, which the next turn enables before
                    // it reads the snapshot.
                    changed.set(notify.notified());
                    break;
                }
                msg = socket.recv() => match msg {
                    Some(Ok(Message::Close(_))) => {
                        super::flush_client_close(&mut socket).await;
                        break 'feed;
                    }
                    None | Some(Err(_)) => break 'feed,
                    Some(Ok(Message::Text(text))) if is_window_feed_ping(text.as_str()) => {
                        // A stopping surface publishes nothing, a pong
                        // included: the socket ends as a refused turn's does.
                        if feed.refusal().is_some() {
                            break 'feed;
                        }
                        if socket.send(Message::text(PONG_FRAME)).await.is_err() {
                            break 'feed; // the client is gone
                        }
                    }
                    // Any other client frame is not read. It ends the wait
                    // as a change does, so the turn's set is sent again.
                    Some(Ok(_)) => break,
                },
            }
        }
    }
}

/// A client's frame on the window feed, in the one shape the feed reads:
/// `ping`, the client's heartbeat, answered with a `pong` on the same socket
/// so the client can time a reply over the feed it holds. It is the frame
/// the tenant event socket reads as its heartbeat and answers the same way.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum WindowFeedClientFrame {
    Ping,
}

/// Whether a client's text frame on the window feed is its `ping`.
fn is_window_feed_ping(text: &str) -> bool {
    matches!(
        serde_json::from_str::<WindowFeedClientFrame>(text),
        Ok(WindowFeedClientFrame::Ping)
    )
}

/// Test seam: run, once, a step a test installed for one host on the task
/// of a read of the window set, at one of two points: before its assembly
/// (between a feed turn's wake and its assembly, or at the head of a list
/// request), or between its assembly and the read of the surface's gate that
/// follows it.
#[cfg(test)]
mod window_feed_probe {
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};

    use crate::WorkspaceHost;

    /// Where in a read of the window set a step runs.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Point {
        BeforeAssembly,
        AfterAssembly,
    }

    type Step = Box<dyn FnOnce() + Send>;

    static STEPS: OnceLock<Mutex<Vec<(usize, Point, Step)>>> = OnceLock::new();

    fn steps() -> std::sync::MutexGuard<'static, Vec<(usize, Point, Step)>> {
        STEPS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn install(host: &Arc<WorkspaceHost>, point: Point, step: impl FnOnce() + Send + 'static) {
        steps().push((Arc::as_ptr(host) as usize, point, Box::new(step)));
    }

    /// Run `step` before the next set a read of `host` assembles.
    pub(super) fn before_next_assembly(
        host: &Arc<WorkspaceHost>,
        step: impl FnOnce() + Send + 'static,
    ) {
        install(host, Point::BeforeAssembly, step);
    }

    /// Run `step` once the next set a read of `host` assembles is assembled.
    pub(super) fn after_next_assembly(
        host: &Arc<WorkspaceHost>,
        step: impl FnOnce() + Send + 'static,
    ) {
        install(host, Point::AfterAssembly, step);
    }

    /// Take back the steps installed for `host` that no read has run; true
    /// when there was one. The steps are keyed by the host's address, so a
    /// test whose read may never reach its step's point takes it back before
    /// the host is dropped.
    pub(super) fn take_back(host: &Arc<WorkspaceHost>) -> bool {
        let key = Arc::as_ptr(host) as usize;
        let mut steps = steps();
        let before = steps.len();
        steps.retain(|(installed, _, _)| *installed != key);
        steps.len() != before
    }

    pub(super) fn run(host: &Arc<WorkspaceHost>, point: Point) {
        let key = Arc::as_ptr(host) as usize;
        let step = {
            let mut steps = steps();
            steps
                .iter()
                .position(|(installed, at, _)| *installed == key && *at == point)
                .map(|at| steps.remove(at).2)
        };
        if let Some(step) = step {
            step();
        }
    }
}

/// The leader gate shared by mint / discard / visibility. Honest-client
/// enforcement, NOT a security boundary: the acting `window_id` is a
/// client-claimed value behind the SHARED launcher bearer (every window of a
/// tenant presents the one tenant token), so any client that can read the roster
/// can present the leader's id. It double-enforces a UI affordance, nothing more.
/// 403 ONLY when a live leader governs the target AND the caller presents a
/// DIFFERENT acting id; a leaderless target and a legacy caller (no acting id,
/// e.g. the desktop launcher) are both allowed.
fn leader_gate(target_leader: Option<String>, acting: Option<&str>) -> Result<(), Box<Response>> {
    match (target_leader, acting) {
        (Some(leader), Some(claim)) if claim != leader => Err(Box::new(crate::error::err(
            StatusCode::FORBIDDEN,
            "not the session leader for this window".into(),
        ))),
        _ => Ok(()),
    }
}

/// Query params carrying the caller's acting window id for the leader gate on a
/// bodyless route (DELETE): `?acting_window_id=<id>`.
#[derive(Deserialize)]
struct ActingWindow {
    #[serde(default)]
    acting_window_id: Option<String>,
}

fn create_window_root_error(error: crate::Error) -> Response {
    crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

/// `POST /api/library/windows` `{kind, workspace_path?, origin?, acting_window_id?, start_terminal?}`:
/// mint a window. The library assigns the id and persists the record; the
/// registry change bridge fires the watch. Returns the assembled record in the
/// feed shape. Leader-gated (honest-client, see [`leader_gate`]).
async fn handle_create_library_window(Host(host): Host, Json(req): Json<CreateWindow>) -> Response {
    if req.start_terminal && req.kind != WindowKind::Workspace {
        return crate::error::err(
            StatusCode::BAD_REQUEST,
            "start_terminal requires a workspace window".into(),
        );
    }
    // A workspace window is minted by the key of the root the client names,
    // one the window feed finds the runtime by without asking any root's
    // filesystem. Resolving the client's spelling asks this root's, so it
    // runs off the runtime.
    let key = if req.kind == WindowKind::Workspace {
        let Some(path) = req.workspace_path.as_deref() else {
            return crate::error::err(StatusCode::BAD_REQUEST, "workspace_path is required".into());
        };
        let key = match host.root_key(Path::new(path)).await {
            Ok(key) => key,
            Err(e) => return create_window_root_error(e),
        };
        let (status, _) = host.canonical_root_status(&key);
        if status != WorkspaceStatus::Running {
            return crate::error::err(
                StatusCode::CONFLICT,
                "workspace is not running; turn it on before opening a window".into(),
            );
        }
        Some(key)
    } else {
        None
    };
    // Leader gate on the TARGET tenant of the mint (the workspace's runtime,
    // found by its key, or the shared terminal tenant for a terminal mint);
    // leaderless establishes leadership at the later /ws connect, so it is
    // allowed.
    let tenant_path = key.as_deref().map(|key| key.to_string_lossy().into_owned());
    if let Err(resp) = leader_gate(
        host.tenant_leader(req.kind, tenant_path.as_deref()),
        req.acting_window_id.as_deref(),
    ) {
        return *resp;
    }
    // Stamp the client-claimed affinity at mint so chan-desktop never opens a
    // native twin for a browser-minted window (honest-client input). A
    // workspace window's record stores the root its runtime was opened at,
    // the path the launcher lists the workspace by and nests its windows
    // under.
    let minted = match key {
        Some(key) => host.mint_workspace_window_with_start(&key, req.origin, req.start_terminal),
        None => host.mint_window_with_origin(req.kind, req.workspace_path, req.origin),
    };
    match minted {
        Ok(record) => Json(record).into_response(),
        Err(e) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE /api/library/windows/{window_id}?acting_window_id=<id>`: discard a
/// window by dropping its record; the change bridge fires the watch, and each
/// client's reconcile then closes the window. `discard_window` reaps the window's
/// own session state (its shared-terminal-tenant session, a workspace tenant's
/// layout blob), so a single registry discard is the authoritative cleanup.
/// Leader-gated on the window's governing tenant (honest-client, see
/// [`leader_gate`]). 404 when no window has that id.
async fn handle_discard_library_window(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
    Query(q): Query<ActingWindow>,
) -> Response {
    if host.window_registry().is_none() {
        return crate::error::err(StatusCode::NOT_FOUND, "window not found".into());
    }
    if let Err(resp) = leader_gate(
        host.window_tenant_leader(&window_id),
        q.acting_window_id.as_deref(),
    ) {
        return *resp;
    }
    match host.discard_window(&window_id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => crate::error::err(StatusCode::NOT_FOUND, "window not found".into()),
        Err(e) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ClaimNativeTerminal {
    library_id: String,
    native_window: String,
}

/// A native surface claims its own host's ordinary terminal row before its
/// page can spawn. Missing rows are 410, distinct from an older server's 404.
async fn handle_claim_native_terminal(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
    Json(req): Json<ClaimNativeTerminal>,
) -> Response {
    let Some(registry) = host.window_registry() else {
        return crate::error::err(
            StatusCode::SERVICE_UNAVAILABLE,
            "window registry unavailable".into(),
        );
    };
    if req.library_id != host.library_id()
        || !registry
            .snapshot()
            .iter()
            .any(|row| row.window_id == window_id)
    {
        return crate::error::err(
            StatusCode::GONE,
            "native terminal window no longer exists".into(),
        );
    }
    match host.claim_native_terminal(&window_id, &req.native_window) {
        Ok(claim) => Json(claim).into_response(),
        Err(error) => crate::error::err(StatusCode::CONFLICT, error.to_string()),
    }
}

#[derive(Deserialize)]
struct AnswerNativeTerminalExit {
    library_id: String,
    claim: chan_library::windows::NativeTerminalClaim,
    keep: bool,
}

async fn handle_answer_native_terminal_exit(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
    Json(req): Json<AnswerNativeTerminalExit>,
) -> Response {
    if req.library_id != host.library_id() {
        return crate::error::err(StatusCode::CONFLICT, "native terminal owner changed".into());
    }
    match host.answer_native_terminal_exit(&window_id, &req.claim, req.keep) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => crate::error::err(StatusCode::CONFLICT, "native terminal exit changed".into()),
        Err(error) => crate::error::err(StatusCode::SERVICE_UNAVAILABLE, error.to_string()),
    }
}

/// Body of `POST /api/library/windows/{window_id}/visibility`.
#[derive(Deserialize)]
struct SetVisibility {
    hidden: bool,
    /// The caller's claimed acting window id for the leader gate; absent on a
    /// legacy / desktop-launcher caller, which the gate allows.
    #[serde(default)]
    acting_window_id: Option<String>,
}

/// `POST /api/library/windows/{window_id}/visibility` `{hidden, acting_window_id?}`:
/// set the window's server-persisted visibility, the source of truth the
/// desktop mirrors on connect. The registry change bridge fires the watch, so
/// every client's feed reflects the new visibility. Leader-gated on the window's
/// governing tenant (honest-client, see [`leader_gate`]). 204 on success; 404
/// when no window has that id. Distinct from `/open` + `/hide`, which dispatch a
/// desktop-bridge op on the native window and do not persist.
async fn handle_set_library_window_visibility(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
    Json(req): Json<SetVisibility>,
) -> Response {
    if let Err(resp) = leader_gate(
        host.window_tenant_leader(&window_id),
        req.acting_window_id.as_deref(),
    ) {
        return *resp;
    }
    match host.set_window_hidden(&window_id, req.hidden) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => crate::error::err(StatusCode::NOT_FOUND, "window not found".into()),
        Err(e) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Body of `PUT /api/library/windows/{window_id}/label`.
#[derive(Deserialize)]
struct SetWindowLabel {
    label: String,
    /// Same honest-client leader claim as visibility/discard. Desktop callers
    /// omit it; a self-managed launcher supplies its tenant leader.
    #[serde(default)]
    acting_window_id: Option<String>,
}

fn normalize_window_label(raw: &str) -> Result<String, &'static str> {
    let label = raw.trim();
    if label.chars().count() > chan_library::windows::MAX_WINDOW_LABEL_CHARS {
        return Err("window label must be 64 characters or fewer");
    }
    if label.chars().any(char::is_control) {
        return Err("window label cannot contain control characters");
    }
    Ok(label.to_string())
}

/// Persist the optional user caption of one ordinary terminal or workspace
/// window. Local rows write straight to this host's registry; an aggregated
/// remote row crosses the desktop bridge so the owning devserver persists it.
/// The generated ordinal and title remain untouched.
async fn handle_set_library_window_label(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
    Json(req): Json<SetWindowLabel>,
) -> Response {
    let label = match normalize_window_label(&req.label) {
        Ok(label) => label,
        Err(message) => return crate::error::err(StatusCode::BAD_REQUEST, message.into()),
    };
    let Some(record) = host
        .assemble_window_records()
        .into_iter()
        .find(|record| record.window_id == window_id)
    else {
        return crate::error::err(StatusCode::NOT_FOUND, "window not found".into());
    };
    if record.control {
        return crate::error::err(
            StatusCode::BAD_REQUEST,
            "control terminals cannot have a label".into(),
        );
    }
    if let Err(resp) = leader_gate(
        host.window_tenant_leader(&window_id),
        req.acting_window_id.as_deref(),
    ) {
        return *resp;
    }
    let local = if host.window_registry().is_some() {
        host.set_window_label(&window_id, label.clone())
    } else {
        Ok(false)
    };
    match local {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => {
            dispatch_window_op(&host, |reply| DesktopWindowOp::SetWindowLabel {
                id: window_id,
                label,
                reply,
            })
            .await
        }
        Err(e) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST /api/library/windows/{window_id}/open`: focus a live window or un-hide a
/// buried one through the desktop window bridge, so the launcher can
/// open a window directly. 204 on success; 409 when no desktop is attached (the
/// standalone serve / devserver surface can't drive a native window).
async fn handle_open_library_window(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::Open {
        id: window_id,
        reply,
    })
    .await
}

/// `POST /api/library/windows/{window_id}/hide`: bury (hide) a window through the
/// desktop window bridge. Notification-free by construction: the bury notice
/// fires only in the desktop's OS-close (`CloseRequested`) handler, not the
/// generic window ops, so a launcher-driven hide skips it. 204 on success; 409
/// when no desktop is attached.
async fn handle_hide_library_window(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::Hide {
        id: window_id,
        reply,
    })
    .await
}

#[derive(Serialize)]
struct LibraryWindowLiveTerminals {
    /// `None` means the row came from a connected devserver whose feed does not
    /// carry a terminal count.
    count: Option<usize>,
}

/// `GET /api/library/windows/{window_id}/live-terminals`: return the number of
/// live terminal sessions the local host associates with this launcher-visible
/// window. This is the same host-wide count as the `cs window rm` guard. A row
/// supplied by the connected-devserver feed returns `count: null` rather than
/// guessing zero; an id absent from the launcher feed returns 404.
async fn handle_library_window_live_terminals(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
) -> Response {
    if !host
        .assemble_window_records()
        .iter()
        .any(|record| record.window_id == window_id)
    {
        return crate::error::err(StatusCode::NOT_FOUND, "window not found".into());
    }
    let local = host.window_registry().is_some_and(|registry| {
        registry
            .snapshot()
            .iter()
            .any(|row| row.window_id == window_id)
    });
    Json(LibraryWindowLiveTerminals {
        count: local.then(|| host.live_terminal_count(&window_id)),
    })
    .into_response()
}

/// `GET /api/library/tmux`: the live tmux control-mode connections in this
/// library's terminals and connected devservers, the same records the window feed carries
/// as `tmux_connections`. `[]` with none.
async fn handle_list_tmux_connections(Host(host): Host) -> Response {
    Json(host.tmux_connections()).into_response()
}

/// `POST /api/library/tmux/{connection}/request`: a request of the live
/// connection `connection` (a control session's id), with the closed
/// `TmuxRequest` object the terminal socket takes (`new-window`, `detach`,
/// `end`, `open-window` with `window`, and the pane-addressed `split`,
/// `focus` and `window-size`). 204 once asked; 404 when no such connection
/// is live; 400 without a body.
async fn handle_tmux_connection_request(
    Host(host): Host,
    AxumPath(connection): AxumPath<String>,
    body: Option<Json<TmuxRequest>>,
) -> Response {
    let Some(Json(request)) = body else {
        return crate::error::err(
            StatusCode::BAD_REQUEST,
            "invalid tmux request: a JSON body with a request is required".into(),
        );
    };
    if let Some(record) = host
        .tmux_connections()
        .into_iter()
        .find(|record| record.connection == connection)
        .filter(|record| record.library_id != host.library_id())
    {
        return dispatch_window_op(&host, |reply| DesktopWindowOp::TmuxRequest {
            library_id: record.library_id,
            connection,
            request,
            reply,
        })
        .await;
    }
    if host.tmux_request(&connection, request) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        crate::error::err(StatusCode::NOT_FOUND, "tmux connection not found".into())
    }
}

/// `POST /api/library/windows/{window_id}/close`: close a native window through
/// the desktop manager, then discard any local durable row. Remote close is
/// routed by the desktop op to the owning devserver. The route does not check
/// live terminals; callers confirm first, and the bridge close has no second
/// native prompt.
async fn handle_close_library_window(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
) -> Response {
    // A hidden local window has no webview to destroy, but the desktop still
    // discards its row before replying false. Remember ownership so that
    // successful discard is not mistaken for an unknown id below.
    let owned = host.window_registry().is_some_and(|registry| {
        registry
            .snapshot()
            .iter()
            .any(|row| row.window_id == window_id)
    });
    let destroyed = match host
        .desktop_bridge()
        .dispatch(|reply| DesktopWindowOp::Close {
            id: window_id.clone(),
            reply,
        })
        .await
    {
        Ok(destroyed) => destroyed,
        Err(msg) => return crate::error::err(StatusCode::CONFLICT, msg),
    };
    match host.discard_window(&window_id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) if destroyed || owned => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => crate::error::err(StatusCode::NOT_FOUND, "window not found".into()),
        Err(e) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_close_phone_library_window(
    Host(host): Host,
    AxumPath(window_id): AxumPath<String>,
) -> Response {
    let destroyed = match host
        .desktop_bridge()
        .dispatch(|reply| DesktopWindowOp::Close {
            id: window_id,
            reply,
        })
        .await
    {
        Ok(destroyed) => destroyed,
        Err(msg) => return crate::error::err(StatusCode::CONFLICT, msg),
    };
    if destroyed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        crate::error::err(StatusCode::NOT_FOUND, "window not found".into())
    }
}

/// `POST /api/library/devservers/{id}/connect`: connect a registered devserver
/// through the desktop bridge -- run its connect command in a control terminal,
/// scrape the token, dial the URL, and open its window. The launcher's Connect
/// button drives this; the desktop handles the `ConnectDevserver` op. 204 on
/// success; 409 (`NO_DESKTOP`) on a surface with no desktop attached, so the
/// action is inert in a plain browser even if the button were shown.
async fn handle_connect_devserver(Host(host): Host, AxumPath(id): AxumPath<String>) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::ConnectDevserver {
        id,
        reply,
    })
    .await
}

/// `POST /api/library/devservers/{id}/disconnect`: disconnect a connected
/// devserver through the desktop bridge -- drop its live connection and windows,
/// back to registered-but-offline. 204 on success; 409 (`NO_DESKTOP`) with no
/// desktop attached.
async fn handle_disconnect_devserver(Host(host): Host, AxumPath(id): AxumPath<String>) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::DisconnectDevserver {
        id,
        reply,
    })
    .await
}

/// `PUT /api/library/devservers/{id}/native-trust`: persist native-IPC consent
/// for one current shared gateway roster row. The desktop bridge validates the
/// authenticated roster target and rejects plain or owned rows.
async fn handle_grant_devserver_native_trust(
    Host(host): Host,
    AxumPath(id): AxumPath<String>,
) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::GrantDevserverNativeTrust {
        id,
        reply,
    })
    .await
}

/// `DELETE /api/library/devservers/{id}/native-trust`: remove persisted consent
/// and wait for the desktop to tear down that row's connection and windows.
async fn handle_revoke_devserver_native_trust(
    Host(host): Host,
    AxumPath(id): AxumPath<String>,
) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::RevokeDevserverNativeTrust {
        id,
        reply,
    })
    .await
}

/// `POST /api/library/devservers/{id}/terminal`: open a standalone-terminal
/// window on a connected devserver through the desktop bridge. 204/409.
async fn handle_devserver_terminal(Host(host): Host, AxumPath(id): AxumPath<String>) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::OpenDevserverTerminal {
        id,
        reply,
    })
    .await
}

/// Body of `POST /api/library/devservers/{id}/workspaces/open`: the remote
/// workspace root to open a window for.
#[derive(Deserialize)]
struct OpenDevserverWorkspace {
    path: String,
    #[serde(default)]
    start_terminal: bool,
}

/// `POST /api/library/devservers/{id}/workspaces/open` `{path, start_terminal?}`: open (or focus)
/// a workspace window rooted at the remote `path` on a connected devserver
/// through the desktop bridge. 204/409.
async fn handle_open_devserver_workspace(
    Host(host): Host,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<OpenDevserverWorkspace>,
) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::OpenDevserverWorkspace {
        id,
        path: body.path,
        start_terminal: body.start_terminal,
        reply,
    })
    .await
}

/// Body of the workspace on/off/forget routes: the remote mount `prefix` to
/// target. It rides the JSON body, not a path segment -- a mount prefix can carry
/// characters axum's `Path` extractor and intervening proxies mangle (`%2F`), and
/// the gateway-proxied path makes it worse. Both `/off` and `/forget` use `force` to override the live-terminal guard; `/on` ignores it.
#[derive(Deserialize)]
struct DevserverWorkspaceRef {
    prefix: String,
    #[serde(default)]
    force: bool,
}

/// Body of `POST /api/library/workspaces/{id}/off`: `force` overrides the
/// live-terminal guard (a destructive off kills the workspace's terminals). The
/// body is OPTIONAL -- an absent/empty body reads `force: false` -- so the field is
/// purely additive; the launcher sends `force: true` on the confirm-retry.
#[derive(Deserialize, Default)]
struct WorkspaceOff {
    #[serde(default)]
    force: bool,
}

/// `POST /api/library/devservers/{id}/workspaces/on` `{prefix}`: turn a connected
/// devserver's workspace (the remote mount `prefix`) on through the desktop
/// bridge. 200 with the workspace's [`LauncherWorkspace`] row, the shape the
/// local `on` answers with, so one turn-on verb has one answer and a caller reads
/// a degraded mount off the row instead of refetching for it. 204 where the
/// desktop holds no row to report: a devserver that answered the turn-on without
/// one, or a local devserver whose toggle the desktop could not complete. 409 on
/// a refusal (`on` never blocks on terminals, so `force` is irrelevant).
async fn handle_devserver_workspace_on(
    Host(host): Host,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<DevserverWorkspaceRef>,
) -> Response {
    set_devserver_workspace_on(&host, id, body.prefix, true, false).await
}

/// `POST /api/library/devservers/{id}/workspaces/off` `{prefix, force}`: turn it
/// off through the desktop bridge. An unforced off of a workspace with live
/// terminals answers [`live_terminals_refusal`] so the launcher can confirm
/// and retry with `force: true` (which force-offs → 204).
async fn handle_devserver_workspace_off(
    Host(host): Host,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<DevserverWorkspaceRef>,
) -> Response {
    set_devserver_workspace_on(&host, id, body.prefix, false, body.force).await
}

/// Shared on/off dispatch for a connected devserver's workspace. Maps the bridge
/// outcome: `Done` → 200 with the row for an on that carried one, 204 otherwise;
/// `NeedsForce` → [`live_terminals_refusal`] (the distinguishable confirm
/// signal); a bridge error → 409 with the message (no desktop attached /
/// devserver not connected). Only the on verb answers with a row: an off reports
/// no state the caller does not already hold, so it keeps its 204.
async fn set_devserver_workspace_on(
    host: &WorkspaceHost,
    id: String,
    prefix: String,
    on: bool,
    force: bool,
) -> Response {
    match host
        .desktop_bridge()
        .dispatch(|reply| DesktopWindowOp::SetDevserverWorkspaceOn {
            id,
            prefix,
            on,
            force,
            reply,
        })
        .await
    {
        Ok(SetWorkspaceOnOutcome::Done { workspace }) => match workspace {
            Some(row) if on => Json(row).into_response(),
            _ => StatusCode::NO_CONTENT.into_response(),
        },
        Ok(SetWorkspaceOnOutcome::NeedsForce { active_terminals }) => {
            live_terminals_refusal(active_terminals)
        }
        Err(msg) => crate::error::err(StatusCode::CONFLICT, msg),
    }
}

/// `POST /api/library/devservers/{id}/workspaces/forget` `{prefix, force}`: forget
/// (unregister) a connected devserver's workspace (the remote mount `prefix`)
/// through the desktop bridge. POST-with-body rather than DELETE -- a DELETE body
/// is poorly supported across clients/proxies. 204/409.
async fn handle_forget_devserver_workspace(
    Host(host): Host,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<DevserverWorkspaceRef>,
) -> Response {
    match host
        .desktop_bridge()
        .dispatch(|reply| DesktopWindowOp::ForgetDevserverWorkspace {
            id,
            prefix: body.prefix,
            force: body.force,
            reply,
        })
        .await
    {
        Ok(SetWorkspaceOnOutcome::Done { .. }) => StatusCode::NO_CONTENT.into_response(),
        Ok(SetWorkspaceOnOutcome::NeedsForce { active_terminals }) => {
            live_terminals_refusal(active_terminals)
        }
        Err(msg) => crate::error::err(StatusCode::CONFLICT, msg),
    }
}

/// `POST /api/library/fs/pick-folder`: open the OS native folder dialog through
/// the desktop bridge and return the chosen directory as a JSON string, or
/// `null` when the user cancels. The launcher's New-Workspace "Browse…" calls
/// this. Not a unit op (it returns a value), so it dials the bridge directly
/// rather than via [`dispatch_window_op`]. 200 with the path/`null` on success;
/// 409 (`NO_DESKTOP`) on a surface with no desktop attached, where the dialog
/// can't run and the launcher keeps its plain text-entry fallback.
async fn handle_pick_folder(Host(host): Host) -> Response {
    match host
        .desktop_bridge()
        .dispatch(|reply| DesktopWindowOp::PickFolder { reply })
        .await
    {
        Ok(path) => Json(path).into_response(),
        Err(msg) => crate::error::err(StatusCode::CONFLICT, msg),
    }
}

/// Dispatch a unit-reply desktop window op and map it to HTTP: `Ok(())` → 204,
/// `Err(msg)` → 409 with the message (no desktop attached, or the manager is
/// gone). 409 keeps these idempotent-ish view ops distinct from a 5xx -- the
/// caller can't drive a native window here, which the body explains.
async fn dispatch_window_op(
    host: &WorkspaceHost,
    make_op: impl FnOnce(oneshot::Sender<Result<(), String>>) -> DesktopWindowOp,
) -> Response {
    match host.desktop_bridge().dispatch(make_op).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(msg) => crate::error::err(StatusCode::CONFLICT, msg),
    }
}

// ---------------------------------------------------------------------------
// Workspaces (`/api/library/workspaces`): list on every surface; add, on, off
// and remove need the desktop loopback (`require_mutable`).
// ---------------------------------------------------------------------------

/// `GET /api/library/workspaces`: one row per registered library workspace (the
/// set `chan list` shows, read live from the host library -- the source of
/// truth), each stamped with whether it is currently served. The on-state is
/// resolved by canonical ROOT (`is_root_mounted`), not by a slug-prefix
/// membership test, so it reads correctly on the desktop -- which mounts tenants
/// at `workspace-<hash>`, a prefix the slug check would never match. Sorted by
/// id for a stable list.
async fn handle_list_workspaces(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
) -> Response {
    let host = &host;
    let mut rows = if state.local_workspaces_allowed {
        scoped_local_workspaces(host)
    } else {
        Vec::new()
    };
    // Append connected devservers' workspaces after the sorted local rows. The
    // feed already tags each with its `devserver_id` + remote `library_id`, and
    // the SPA groups them by `devserver_id`, so local rows stay first.
    if let Some(feed) = host.devserver_feed() {
        rows.extend(feed.workspaces());
    }
    Json(rows).into_response()
}

fn local_workspace_refusal() -> Response {
    crate::error::err(
        StatusCode::FORBIDDEN,
        "local workspaces and terminals are unavailable on mobile".into(),
    )
}

fn require_local_workspace(state: &LauncherState) -> Result<(), Box<Response>> {
    if state.local_workspaces_allowed {
        Ok(())
    } else {
        Err(Box::new(local_workspace_refusal()))
    }
}

/// A workspace's display label: its directory basename. The launcher falls back
/// to the path basename when the label is empty, so the two agree.
fn workspace_label(root: &Path) -> String {
    root.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

/// The serve address for a mutating workspace handler, or the error response to
/// return instead. `serve_addr=None` is the read-only surface, with nowhere to
/// mount a workspace → 403. A present-but-unfilled cell means a request landed
/// before the embedder finished binding → 503 (momentary).
/// The `Response` is boxed to keep the `Err` variant small (`clippy::result_large_err`).
fn require_mutable(state: &LauncherState) -> Result<SocketAddr, Box<Response>> {
    match state.serve_addr.as_ref() {
        None => Err(Box::new(crate::error::err(
            StatusCode::FORBIDDEN,
            "workspace mutation is available only on the desktop loopback; manage a devserver's \
                 workspaces from the desktop app or the CLI"
                .into(),
        ))),
        Some(cell) => match cell.get() {
            Some(addr) => Ok(*addr),
            None => Err(Box::new(crate::error::err(
                StatusCode::SERVICE_UNAVAILABLE,
                "launcher not ready".into(),
            ))),
        },
    }
}

/// Resolve a launcher `workspace_id` (the route prefix without its leading slash)
/// to `(prefix, registration)` against the live host library, or `None` when no
/// registered workspace maps to it. Mirrors the devserver's stable prefix
/// mapping, computed from each row's stored canonical root
/// ([`registered_workspace_prefix`]) the way the list names it, so resolving one
/// root never waits on another root's filesystem. Handlers that answer with a
/// row take the registration, which carries the label, rather than scanning the
/// library again.
fn resolve_registered_workspace(
    host: &WorkspaceHost,
    id: &str,
) -> Option<(String, KnownWorkspace)> {
    let prefix = format!("/{id}");
    host.library()
        .list_workspaces()
        .into_iter()
        .find(|ws| {
            registered_workspace_prefix(&ws.root_path).ok().as_deref() == Some(prefix.as_str())
        })
        .map(|ws| (prefix, ws))
}

/// [`resolve_registered_workspace`] for the handlers that need only the root.
fn resolve_workspace(host: &WorkspaceHost, id: &str) -> Option<(String, PathBuf)> {
    resolve_registered_workspace(host, id).map(|(prefix, ws)| (prefix, ws.root_path))
}

/// A launcher row's `on`: a tenant is mounted at this root and is not being
/// torn down.
///
/// `unavailable` counts, because the mount IS up: the tenant keeps its live
/// terminals and buffers, the only action that helps is still turning it off,
/// and the toggle must offer that rather than a "Turn on" that re-enters the
/// same mount and changes nothing. This is what a connected devserver already
/// reports for the same condition (`DevserverState::entry_from_record` keys
/// `on` off the mount, not the status), so local and remote rows read alike.
///
/// Only the health checks write `unavailable`, and only for a root they find
/// mounted (`WorkspaceHost::reconcile_root_health`), and a close clears the
/// overlay. So a stopped row reaches this arm only when a close lands between
/// that mounted check and its insert, and the next `off` or mount attempt for
/// that root clears it.
fn launcher_row_on(status: WorkspaceStatus) -> bool {
    matches!(
        status,
        WorkspaceStatus::Running | WorkspaceStatus::Unavailable
    )
}

/// The per-tenant serve config the launcher mounts a workspace with. Mirrors the
/// devserver's `tenant_config`: a tokened tenant (`no_token:false`) at its stable
/// public slug, served in-process under the host's listener.
fn tenant_config(addr: SocketAddr, prefix: &str) -> ServeConfig {
    ServeConfig {
        addr,
        no_token: false,
        prefix: prefix.to_string(),
        idle_timeout: None,
        open_browser: false,
        search_aggression: None,
        settings_disabled: false,
        verbose: false,
    }
}

#[derive(Deserialize)]
struct AddWorkspace {
    path: String,
    /// Optional display name; empty/absent keeps the directory basename.
    #[serde(default)]
    label: Option<String>,
}

fn add_workspace_prefix_error(error: crate::Error) -> Response {
    crate::error::err(StatusCode::BAD_REQUEST, error.to_string())
}

fn workspace_registration_task_error(error: impl std::fmt::Display) -> Response {
    crate::error::err(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("workspace registration task failed: {error}"),
    )
}

/// The refusal of an add or an on whose root did not answer within the mount
/// bound. 503 with no `Retry-After`: nothing says when the root will answer.
fn mount_timed_out_refusal(root: &Path) -> Response {
    crate::error::err(
        StatusCode::SERVICE_UNAVAILABLE,
        crate::error::mount_timed_out(root),
    )
}

/// `POST /api/library/workspaces` `{path}`: register the local folder in the host
/// library and mount it (on), persisting its on-state. Returns the new row.
/// Loopback-only.
///
/// The workspace mounts at the prefix derived from the root its registry row
/// stores, whichever spelling of it `path` is, which is the prefix a devserver
/// mounts the same workspace at, so the two find one tenant.
///
/// Everything the add asks of the root, its registration and its open,
/// shares the devserver mount's bound, counted from the request's
/// start. A root that stops answering in any of them is refused at the bound,
/// and an open waiting on it gives the root's lock back to a close or a
/// removal when it is dropped there.
///
/// A root the surface's [`MountAdmission`] refuses, as a stopping devserver's
/// refuses every root, is answered with that refusal before anything is
/// registered.
async fn handle_add_workspace(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    Json(req): Json<AddWorkspace>,
) -> Response {
    if let Err(response) = require_local_workspace(&state) {
        return *response;
    }
    let started = tokio::time::Instant::now();
    let addr = match require_mutable(&state) {
        Ok(addr) => addr,
        Err(resp) => return *resp,
    };
    let root = Path::new(&req.path);
    if let Some(refusal) = state.refuse_mount(root) {
        return refusal;
    }
    match tokio::time::timeout_at(
        started + crate::WORKSPACE_MOUNT_TIMEOUT,
        add_workspace(&host, addr, root, req.label.clone()),
    )
    .await
    {
        Ok(response) => response,
        Err(_) => mount_timed_out_refusal(root),
    }
}

/// [`handle_add_workspace`]'s steps on `root`, unbounded.
async fn add_workspace(
    host: &WorkspaceHost,
    addr: SocketAddr,
    root: &Path,
    label: Option<String>,
) -> Response {
    // Registering and opening the root ask its filesystem, so both run off
    // the runtime: an add of a root that stopped answering waits on the
    // blocking pool, not on a worker every other request needs.
    let key = match host.root_key(root).await {
        Ok(key) => key,
        Err(error) => {
            return crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        }
    };
    let registration = host.register_workspace_keyed(root, &key, label);
    #[cfg(test)]
    let registration = registration_probe::observe(registration);
    let registered = match registration.await {
        Ok(ws) => ws,
        Err(crate::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen)) => {
            return workspace_still_releasing();
        }
        Err(crate::Error::Core(error)) => {
            return crate::error::err(StatusCode::BAD_REQUEST, error.to_string());
        }
        Err(crate::Error::Io(error)) => return workspace_registration_task_error(error),
        Err(error) => return crate::error::err(StatusCode::BAD_REQUEST, error.to_string()),
    };
    let prefix = match registered_workspace_prefix(&registered.root_path) {
        Ok(prefix) => prefix,
        Err(e) => return add_workspace_prefix_error(e),
    };
    match host
        .open_or_get_registered_workspace_on(&registered.root_path, tenant_config(addr, &prefix))
        .await
    {
        Ok(hosted) => {
            // A freshly added workspace is always local (no devserver), so the
            // shared builder's row is the whole answer.
            Json(local_launcher_row(
                host,
                host.library_id(),
                hosted.prefix.trim_start_matches('/').to_string(),
                &registered,
            ))
            .into_response()
        }
        Err(crate::Error::Core(e @ chan_workspace::ChanError::WorkspaceFdPressure { .. })) => {
            crate::error::err_from(&e)
        }
        Err(crate::Error::Core(chan_workspace::ChanError::WorkspaceLocked)) => {
            workspace_open_elsewhere()
        }
        Err(crate::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen)) => {
            workspace_still_releasing()
        }
        Err(e @ crate::Error::ShuttingDown(_)) => {
            crate::error::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string())
        }
        Err(e) => crate::error::err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[cfg(test)]
mod registration_probe {
    use std::cell::RefCell;
    use std::future::{poll_fn, Future};

    tokio::task_local! {
        pub(super) static PENDING: RefCell<Option<tokio::sync::oneshot::Sender<tokio::time::Instant>>>;
    }

    /// Tell the fixture when the registration has polled its permit wait. Key
    /// resolution may use any amount of real time before that timer starts.
    pub(super) async fn observe<F: Future>(future: F) -> F::Output {
        tokio::pin!(future);
        poll_fn(|cx| {
            let result = future.as_mut().poll(cx);
            if result.is_pending() {
                let _ = PENDING.try_with(|pending| {
                    if let Some(pending) = pending.borrow_mut().take() {
                        let _ = pending.send(tokio::time::Instant::now());
                    }
                });
            }
            result
        })
        .await
    }
}

/// `POST /api/library/workspaces/{id}/on`: mount the registered workspace at its
/// SAME stable prefix (minting a fresh tenant token), persisting on. 200 with
/// the workspace's row on every success, the same shape `add` answers with, so
/// one idempotent verb has one answer: a mount whose root is unreachable, gone
/// or replaced comes back `on: true` with `status: "unavailable"` and the reason
/// in `error`, which the caller acts on instead of reading a bare 204 as health.
/// The row carries the health last published: an already-mounted root is
/// rechecked before the answer unless an earlier recheck whose caller left is
/// still in flight, and then a root that has stopped answering reads running
/// until the health probe marks it.
/// The open and a mounted root's recheck share the devserver mount's bound,
/// counted from the request's start, as the add's steps do.
/// A root the surface's [`MountAdmission`] refuses is answered with that
/// refusal before the host is asked, mounted or not.
/// Loopback-only.
async fn handle_workspace_on(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(response) = require_local_workspace(&state) {
        return *response;
    }
    let started = tokio::time::Instant::now();
    let addr = match require_mutable(&state) {
        Ok(addr) => addr,
        Err(resp) => return *resp,
    };
    let Some((prefix, registered)) = resolve_registered_workspace(&host, &id) else {
        return crate::error::err(StatusCode::NOT_FOUND, "workspace not found".into());
    };
    let root = registered.root_path.clone();
    if let Some(refusal) = state.refuse_mount(&root) {
        return refusal;
    }
    let opening = host.open_or_get_registered_workspace_on(&root, tenant_config(addr, &prefix));
    let Ok(opened) =
        tokio::time::timeout_at(started + crate::WORKSPACE_MOUNT_TIMEOUT, opening).await
    else {
        return mount_timed_out_refusal(&root);
    };
    match opened {
        Ok(_) => Json(local_launcher_row(
            &host,
            host.library_id(),
            id,
            &registered,
        ))
        .into_response(),
        Err(crate::Error::Core(e @ chan_workspace::ChanError::WorkspaceFdPressure { .. })) => {
            crate::error::err_from(&e)
        }
        Err(crate::Error::Core(chan_workspace::ChanError::WorkspaceLocked)) => {
            workspace_open_elsewhere()
        }
        Err(crate::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen)) => {
            workspace_still_releasing()
        }
        Err(e @ crate::Error::ShuttingDown(_)) => {
            crate::error::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string())
        }
        Err(e) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// What the off answers for an error of the host's close. A close whose
/// teardown has not let the workspace go at its bound, and an off while that
/// teardown still runs, answer the refusal of a root still releasing
/// ([`workspace_still_releasing`]). Every other error is a server error with
/// its own sentence.
fn workspace_off_error(error: crate::Error, root: &Path) -> Response {
    match error {
        crate::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen) => {
            workspace_still_releasing()
        }
        error @ crate::Error::UnwrittenText { .. } => {
            crate::routes::unwritten_text_refusal(&error, Some(root))
        }
        crate::Error::EditorsStillWriting => crate::error::editors_still_writing(),
        error => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// `POST /api/library/workspaces/{id}/off`: unmount (release the per-workspace
/// flock), keep the registration, and persist off. Live terminal sessions return [`live_terminals_refusal`] unless the optional JSON body sets `force: true`. Requires a mutable launcher.
///
/// An off whose teardown has not let the workspace go at the close's bound answers 503, `Retry-After: 1` and the words `workspace is still releasing; retry`, and so does every off of that workspace while the teardown still runs. The workspace is off and unmounted behind that answer, and its row reads the words until the teardown returns. Before it closes anything the off holds the workspace's editors, and while a session's text reached neither its file nor its record it answers 409 `unsaved_documents` with the paths, the workspace mounted and every session open, whether or not the body sets `force`, which closes over live terminals alone; a hold that does not answer within its bound answers 503 with words that say editing resumes when the hold ends. The close runs as a task of its own, so a request dropped meanwhile leaves it to finish.
async fn handle_workspace_off(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_local_workspace(&state) {
        return *response;
    }
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    // Optional `{ force }` body (additive -- absent/empty reads `force: false`).
    let force = serde_json::from_slice::<WorkspaceOff>(&body)
        .unwrap_or_default()
        .force;
    let Some((_allocated, root)) = resolve_workspace(&host, &id) else {
        return crate::error::err(StatusCode::NOT_FOUND, "workspace not found".into());
    };
    // The close runs as a task of its own: a request dropped meanwhile drops
    // only its wait, and the close goes on past the hold it was waiting for.
    let closing = crate::routes::run_to_end("turn-off", {
        let (host, root) = (Arc::clone(&host), root.clone());
        async move { host.close_workspace_for_root(&root, force).await }
    });
    let closed = match closing.await {
        Ok(closed) => closed,
        Err(failed) => return failed.into_response(),
    };
    match closed {
        Ok(WorkspaceLifecycleOutcome::Completed | WorkspaceLifecycleOutcome::NotFound) => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(WorkspaceLifecycleOutcome::Refused { active_terminals }) => {
            live_terminals_refusal(active_terminals)
        }
        Err(e) => workspace_off_error(e, &root),
    }
}

/// `DELETE /api/library/workspaces/{id}`: unmount if mounted, then UNREGISTER the
/// workspace from the host library (the single registry) so it disappears
/// everywhere. Live terminals return 409 unless `force=true`. A mutable launcher
/// is required. 404 when no workspace maps to the id. A removal that meets an
/// earlier call of this process on the root that has not let go answers as the
/// add and the on do: 503, `Retry-After: 1` and the words `workspace is still
/// releasing; retry`. One that meets another process's writer lock answers as
/// they do too: 409 and the sentence of [`workspace_open_elsewhere`].
///
/// A surface with a [`WorkspaceRemoval`] runs that in place of the host's
/// removal, and answers what it returns the same way.
///
/// The removal wipes the workspace's editor recovery records and drafts, so
/// while its record store holds a record, or its drafts a draft that holds
/// text, it refuses: 409 `unsaved_documents` naming the store, what it holds
/// and the discard ([`held_records_refusal`](crate::routes::held_records_refusal)),
/// a mounted workspace before it lets it go, mounted, registered and on, and
/// one the store gains during the close with the workspace registered and
/// off. This route offers no discard. The removal runs as a task of its own,
/// so a request dropped meanwhile leaves it to finish.
async fn handle_remove_workspace(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ForceQuery>,
) -> Response {
    if let Err(response) = require_local_workspace(&state) {
        return *response;
    }
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    let Some((prefix, root)) = resolve_workspace(&host, &id) else {
        return crate::error::err(StatusCode::NOT_FOUND, "workspace not found".into());
    };
    // The removal runs as a task of its own, as a turn-off's close does.
    let removal: futures::future::BoxFuture<'static, _> = match &state.removal {
        Some(removal) => removal(prefix, query.force),
        None => {
            let (host, root, force) = (Arc::clone(&host), root.clone(), query.force);
            Box::pin(async move { host.remove_workspace_for_root(&root, force).await })
        }
    };
    let removed = match crate::routes::run_to_end("removal", removal).await {
        Ok(removed) => removed,
        Err(failed) => return failed.into_response(),
    };
    match removed {
        Ok(WorkspaceLifecycleOutcome::Completed) => StatusCode::NO_CONTENT.into_response(),
        Ok(WorkspaceLifecycleOutcome::NotFound) => {
            crate::error::err(StatusCode::NOT_FOUND, "workspace not found".into())
        }
        Ok(WorkspaceLifecycleOutcome::Refused { active_terminals }) => {
            live_terminals_refusal(active_terminals)
        }
        Err(crate::Error::Core(chan_workspace::ChanError::WorkspaceLocked)) => {
            workspace_open_elsewhere()
        }
        Err(crate::Error::Core(chan_workspace::ChanError::WorkspaceAlreadyOpen)) => {
            workspace_still_releasing()
        }
        Err(crate::Error::Core(error @ chan_workspace::ChanError::UnsavedRecoveryText { .. })) => {
            crate::routes::held_records_refusal(&error, &[], Some(&root))
        }
        Err(error @ crate::Error::UnwrittenText { .. }) => {
            crate::routes::unwritten_text_refusal(&error, Some(&root))
        }
        Err(crate::Error::EditorsStillWriting) => crate::error::editors_still_writing(),
        Err(e) => crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Devservers (`/api/library/devservers`). The set lives in chan-desktop's config,
// reached through an installed `DevserverRegistry` (see `devserver_registry.rs`).
// The desktop loopback installs one; the headless devserver/gateway leaves it
// `None`, where the routes serve an empty list and 404 every mutation.
// ---------------------------------------------------------------------------

/// `GET /api/library/devservers`: every configured devserver (tokens elided).
/// Served on ALL surfaces with NO `serve_addr` gate: a surface with no registry
/// installed (the headless devserver/gateway) returns an empty list, which is
/// exactly the spec -- a devserver-served launcher has no other devservers to
/// list. Infallible, mirroring the window feed.
async fn handle_list_devservers(Host(host): Host) -> Json<Vec<DevserverEntry>> {
    Json(
        host.devserver_registry()
            .map(|reg| reg.list())
            .unwrap_or_default(),
    )
}

/// `POST /api/library/devservers` `{url, label?, script?, token?}`: register a
/// devserver, returning the stored row with its assigned id (token elided).
/// Loopback-only ([`require_mutable`] → 403 on the read-only surface). A registry
/// rejection (a bad URL) maps to 400; no registry installed maps to 404
/// (defensive -- the desktop loopback always installs one).
async fn handle_add_devserver(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    Json(input): Json<DevserverInput>,
) -> Response {
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    let Some(reg) = host.devserver_registry() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "devserver registry is not available on this surface".into(),
        );
    };
    match reg.add(input) {
        Ok(entry) => Json(entry).into_response(),
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

/// `PUT /api/library/devservers/{id}` `{url, label?, script?, token?, clear_token?}`:
/// edit a devserver in place; a blank/absent `token` keeps the stored one unless
/// `clear_token` is true (the phone's registry also clears it when the edit
/// moves the address to another origin). Loopback-only. 404 when no devserver has the id (or no
/// registry is installed); 400 on a registry rejection.
async fn handle_update_devserver(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    AxumPath(id): AxumPath<String>,
    Json(input): Json<DevserverInput>,
) -> Response {
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    let Some(reg) = host.devserver_registry() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "devserver registry is not available on this surface".into(),
        );
    };
    match reg.update(&id, input) {
        Ok(Some(entry)) => Json(entry).into_response(),
        Ok(None) => crate::error::err(StatusCode::NOT_FOUND, "devserver not found".into()),
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

/// `DELETE /api/library/devservers/{id}`: remove a devserver. Loopback-only.
/// 404 when no devserver has the id (or no registry is installed); 400 on a
/// registry rejection.
async fn handle_remove_devserver(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    let Some(reg) = host.devserver_registry() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "devserver registry is not available on this surface".into(),
        );
    };
    match reg.remove(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => crate::error::err(StatusCode::NOT_FOUND, "devserver not found".into()),
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

// ---------------------------------------------------------------------------
// Gateways (`/api/library/gateways`). The persisted set lives in the desktop
// config, reached through an installed `GatewayRegistry` (mirror of the
// devserver block above); connect/disconnect are desktop-bridge ops on the
// host-stated router.
// ---------------------------------------------------------------------------

/// `GET /api/library/gateways`: every configured gateway with its live
/// connection state. A registry-less surface (headless devserver, plain
/// `chan serve`) returns the empty list.
async fn handle_list_gateways(Host(host): Host) -> Json<Vec<GatewayEntry>> {
    Json(
        host.gateway_registry()
            .map(|reg| reg.list())
            .unwrap_or_default(),
    )
}

/// `POST /api/library/gateways` `{url, label?}`: configure a gateway,
/// returning the stored row. Save just adds -- no probe; a wrong URL
/// surfaces on the first connect. Loopback-only ([`require_mutable`] → 403
/// on the read-only surface). A registry rejection (bad or duplicate URL)
/// maps to 400; no registry installed maps to 404 (defensive -- the desktop
/// loopback always installs one).
async fn handle_add_gateway(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    Json(input): Json<GatewayInput>,
) -> Response {
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    let Some(reg) = host.gateway_registry() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "gateway registry is not available on this surface".into(),
        );
    };
    match reg.add(input) {
        Ok(entry) => Json(entry).into_response(),
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

/// `PUT /api/library/gateways/{id}` `{url, label?}`: rename a gateway in
/// place. `label` is full-replace (empty derives the badge from the URL
/// host); the URL is the gateway's identity and must match the stored
/// origin when present (changing it is a remove + re-add). Loopback-only.
/// 404 when no gateway has the id (or no registry is installed); 400 on a
/// registry rejection (a URL change).
async fn handle_update_gateway(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    AxumPath(id): AxumPath<String>,
    Json(input): Json<GatewayInput>,
) -> Response {
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    let Some(reg) = host.gateway_registry() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "gateway registry is not available on this surface".into(),
        );
    };
    match reg.update(&id, input) {
        Ok(Some(entry)) => Json(entry).into_response(),
        Ok(None) => crate::error::err(StatusCode::NOT_FOUND, "gateway not found".into()),
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

/// `DELETE /api/library/gateways/{id}`: remove a gateway; the desktop side
/// cascades (roster poll stopped, rostered connections torn down,
/// synthesized rows dropped). Loopback-only. 404 when no gateway has the id
/// (or no registry is installed); 400 on a registry rejection.
async fn handle_remove_gateway(
    Host(host): Host,
    State(state): State<Arc<LauncherState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_mutable(&state) {
        return *resp;
    }
    let Some(reg) = host.gateway_registry() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "gateway registry is not available on this surface".into(),
        );
    };
    match reg.remove(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => crate::error::err(StatusCode::NOT_FOUND, "gateway not found".into()),
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

/// `POST /api/library/gateways/{id}/connect`: connect a configured gateway
/// through the desktop bridge -- discovery, browser sign-in hand-off when no
/// credential is stored, roster fetch, poll spawn. 204 on success; 409
/// (`NO_DESKTOP`) on a surface with no desktop attached.
async fn handle_connect_gateway(Host(host): Host, AxumPath(id): AxumPath<String>) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::ConnectGateway { id, reply }).await
}

/// `POST /api/library/gateways/{id}/disconnect`: disconnect a connected
/// gateway through the desktop bridge -- poll stopped, rostered connections
/// torn down, disabled intent persisted. 204 on success; 409 (`NO_DESKTOP`)
/// with no desktop attached.
async fn handle_disconnect_gateway(Host(host): Host, AxumPath(id): AxumPath<String>) -> Response {
    dispatch_window_op(&host, |reply| DesktopWindowOp::DisconnectGateway {
        id,
        reply,
    })
    .await
}

/// `POST /api/library/gateways/{id}/wireguard-key`: generate a WireGuard key
/// pair for a configured gateway through the desktop bridge, replacing any
/// earlier key. 200 with the row, its public key now set; 400
/// ([`WIREGUARD_NOT_OFFERED`](crate::WIREGUARD_NOT_OFFERED)) when the
/// gateway's discovery offers no enrollment, with nothing written; 404 when
/// no gateway has the id; 409 with the message on a failure or with no
/// desktop attached (`NO_DESKTOP`).
async fn handle_generate_gateway_wireguard_key(
    Host(host): Host,
    AxumPath(id): AxumPath<String>,
) -> Response {
    match host
        .desktop_bridge()
        .dispatch(|reply| DesktopWindowOp::GenerateWireguardKey { id, reply })
        .await
    {
        Ok(WireguardKeyOutcome::Generated(entry)) => Json(entry).into_response(),
        Ok(WireguardKeyOutcome::NotFound) => {
            crate::error::err(StatusCode::NOT_FOUND, "gateway not found".into())
        }
        Ok(WireguardKeyOutcome::NotOffered) => {
            crate::error::err(StatusCode::BAD_REQUEST, crate::WIREGUARD_NOT_OFFERED.into())
        }
        Err(msg) => crate::error::err(StatusCode::CONFLICT, msg),
    }
}

// ---------------------------------------------------------------------------
// Local-library colour (`/api/library/local-color`). The value lives in the
// desktop config, reached through an installed `LocalColorStore`. GET is served
// on every surface (no store → `null`); PUT is loopback-only.
// ---------------------------------------------------------------------------

/// The local-library pane-highlight colour as the launcher reads/writes it:
/// `color` is a hex string (`#rrggbb`) or `null` for the default accent.
#[derive(Serialize, Deserialize)]
struct LocalColor {
    color: Option<String>,
}

/// `GET /api/library/local-color`: the local library's pane-highlight colour
/// (`{ color }`), or `{ color: null }` on a surface with no store installed (the
/// default accent). Served on all surfaces, infallible.
async fn handle_get_local_color(Host(host): Host) -> Json<LocalColor> {
    let color = host.local_color_store().and_then(|store| store.get());
    Json(LocalColor { color })
}

/// `PUT /api/library/local-color` `{ color }`: set the library's own
/// pane-highlight colour (`null` clears it to the default). Available on EVERY
/// surface, NOT loopback-only: a library's colour belongs to that library and is
/// set from a pane's focus-border menu on its OWN serving host -- local windows
/// hit the desktop loopback, a devserver window hits that devserver. The bearer
/// gate (the per-surface launcher token) is the auth; there is no `require_mutable`
/// because this mutates the surface's OWN library, not someone else's. 204 on
/// success; 404 when no store is installed; 400 on a persist failure.
async fn handle_set_local_color(Host(host): Host, Json(body): Json<LocalColor>) -> Response {
    let Some(store) = host.local_color_store() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "local color is not available on this surface".into(),
        );
    };
    match store.set(body.color) {
        Ok(()) => {
            // Broadcast the change so every open window of this library
            // live-updates its `--pane-highlight-color` (and new windows read
            // fresh).
            host.notify_local_color_change();
            StatusCode::NO_CONTENT.into_response()
        }
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

/// `GET /api/library/local-color/watch`: a WebSocket that pushes the library's
/// pane-highlight colour (`{ color }`) on connect and on every change, so a pane
/// live-updates `--pane-highlight-color` without polling. Bearer-gated via the
/// `?t=` query token (a browser WS can't set a header), like the window watch.
/// One endpoint serves both surfaces: a local window hits the desktop loopback,
/// a devserver window hits that devserver.
async fn handle_watch_local_color(Host(host): Host, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| watch_local_color(socket, host))
}

/// Push a `{ color }` snapshot on connect and on every colour change. Mirrors
/// [`watch_library_windows`]: arm the change waiter BEFORE the snapshot so a
/// change between snapshot and await is never missed; the loop ends when the
/// client disconnects. Driven by the dedicated `local_color_notify` (fired by
/// [`handle_set_local_color`]), so it does not wake on unrelated window changes.
async fn watch_local_color(mut socket: WebSocket, host: Arc<WorkspaceHost>) {
    let notify = host.local_color_notify();
    let changed = notify.notified();
    tokio::pin!(changed);
    loop {
        changed.as_mut().enable();
        let color = host.local_color_store().and_then(|store| store.get());
        let frame = match serde_json::to_string(&LocalColor { color }) {
            Ok(frame) => frame,
            Err(_) => break,
        };
        if socket.send(Message::text(frame)).await.is_err() {
            break; // the client is gone
        }
        tokio::select! {
            _ = changed.as_mut() => {
                changed.set(notify.notified());
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_))) => {
                    super::flush_client_close(&mut socket).await;
                    break;
                }
                None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
struct LocalTheme {
    theme: Option<String>,
}

/// `GET /api/library/local-theme`: the launcher's light/dark choice
/// (`{ theme }`), or `{ theme: null }` on a surface with no store installed
/// (follow the OS). Served on all surfaces, infallible. A headless devserver
/// installs none, so a devserver or remote terminal window reads `null` here.
async fn handle_get_local_theme(Host(host): Host) -> Json<LocalTheme> {
    let theme = host.local_theme_store().and_then(|store| store.get());
    Json(LocalTheme { theme })
}

/// `PUT /api/library/local-theme` `{ theme }`: set the launcher's light/dark
/// choice (`null` clears it back to OS-follow). Surface-bearer gated like
/// local-color, with no `require_mutable`: it writes the surface's OWN machine
/// theme, not someone else's. 204 on success; 404 when no store is installed
/// (so a store-less surface answers 404, never 403); 400 on a persist failure.
async fn handle_set_local_theme(Host(host): Host, Json(body): Json<LocalTheme>) -> Response {
    let Some(store) = host.local_theme_store() else {
        return crate::error::err(
            StatusCode::NOT_FOUND,
            "local theme is not available on this surface".into(),
        );
    };
    match store.set(body.theme) {
        Ok(()) => {
            // Broadcast so every open local standalone terminal window
            // live-retitles, and a newly opened one reads the fresh value.
            host.notify_local_theme_change();
            StatusCode::NO_CONTENT.into_response()
        }
        Err(msg) => crate::error::err(StatusCode::BAD_REQUEST, msg),
    }
}

/// `GET /api/library/local-theme/watch`: a WebSocket that pushes the launcher
/// theme (`{ theme }`) on connect and on every change, so a local standalone
/// terminal window re-themes without polling. Bearer-gated via the `?t=` query
/// token, like the local-colour watch.
async fn handle_watch_local_theme(Host(host): Host, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| watch_local_theme(socket, host))
}

/// Push a `{ theme }` snapshot on connect and on every theme change. Mirrors
/// [`watch_local_color`], driven by the dedicated `local_theme_notify`.
async fn watch_local_theme(mut socket: WebSocket, host: Arc<WorkspaceHost>) {
    let notify = host.local_theme_notify();
    let changed = notify.notified();
    tokio::pin!(changed);
    loop {
        changed.as_mut().enable();
        let theme = host.local_theme_store().and_then(|store| store.get());
        let frame = match serde_json::to_string(&LocalTheme { theme }) {
            Ok(frame) => frame,
            Err(_) => break,
        };
        if socket.send(Message::text(frame)).await.is_err() {
            break; // the client is gone
        }
        tokio::select! {
            _ = changed.as_mut() => {
                changed.set(notify.notified());
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_))) => {
                    super::flush_client_close(&mut socket).await;
                    break;
                }
                None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}

#[cfg(test)]
#[path = "library_command_capability_tests.rs"]
mod command_capability_tests;

#[cfg(test)]
mod launcher_host_lifetime_tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, OnceLock, RwLock};

    use axum::body::{to_bytes, Body};
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use chan_workspace::Library;
    use tower::ServiceExt;

    use super::{installed_launcher_router, launcher_listener_proof_mac, launcher_router};
    use crate::WorkspaceHost;

    fn host() -> (tempfile::TempDir, Arc<WorkspaceHost>) {
        let cfg = tempfile::tempdir().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(library, crate::route_builder()));
        (cfg, host)
    }

    #[tokio::test]
    async fn listener_proof_answers_only_on_mobile_installs() {
        let (_cfg, host) = host();
        let nonce = [9u8; 32];
        let peer: SocketAddr = "127.0.0.1:47001".parse().unwrap();
        let local: SocketAddr = "127.0.0.1:47002".parse().unwrap();
        let request = || {
            let mut request = Request::builder()
                .method("POST")
                .uri("/_chan/mobile/listener-proof")
                .body(Body::from(nonce.to_vec()))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(crate::metrics::MeteredPeerAddr(peer)));
            request
        };
        let remote = launcher_router(Arc::clone(&host), None, None);
        let get_proof = Request::builder()
            .method("GET")
            .uri("/_chan/mobile/listener-proof")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            remote.clone().oneshot(get_proof).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            remote.oneshot(request()).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );

        let key = Arc::new([7u8; 32]);
        let addr = Arc::new(OnceLock::new());
        addr.set(local).unwrap();
        let proof_addr = Arc::new(RwLock::new(Some(local)));
        let mobile = super::installed_phone_launcher_router(
            &host,
            None,
            Arc::clone(&addr),
            Arc::clone(&key),
            Arc::clone(&proof_addr),
        );
        let response = mobile.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let answer = to_bytes(response.into_body(), 32).await.unwrap();
        assert_eq!(
            answer.as_ref(),
            launcher_listener_proof_mac(&key, &nonce, peer, local)
        );
        assert_ne!(
            answer.as_ref(),
            launcher_listener_proof_mac(&key, &nonce, "127.0.0.1:47003".parse().unwrap(), local)
        );
        let rebound: SocketAddr = "127.0.0.1:47004".parse().unwrap();
        *proof_addr.write().unwrap() = Some(rebound);
        let response = mobile.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let answer = to_bytes(response.into_body(), 32).await.unwrap();
        assert_eq!(
            answer.as_ref(),
            launcher_listener_proof_mac(&key, &nonce, peer, rebound)
        );
        let mut short = Request::builder()
            .method("POST")
            .uri("/_chan/mobile/listener-proof")
            .body(Body::from(vec![0u8; 31]))
            .unwrap();
        short
            .extensions_mut()
            .insert(ConnectInfo(crate::metrics::MeteredPeerAddr(peer)));
        assert_eq!(
            mobile.oneshot(short).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }

    async fn assert_stopped(router: &axum::Router, method: &str, path: &str) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"error": "the workspace host has stopped"})
        );
    }

    #[test]
    fn an_installed_launcher_without_a_host_router_does_not_keep_the_host() {
        let (_cfg, host) = host();
        let released = Arc::downgrade(&host);

        crate::install_launcher_root_fallback(&host, None, None);
        drop(host);

        assert!(
            released.upgrade().is_none(),
            "the installed launcher kept a host with no router alive"
        );
    }

    #[test]
    fn a_direct_launcher_router_still_keeps_its_host() {
        let (_cfg, host) = host();
        let retained = Arc::downgrade(&host);

        let router = launcher_router(host.clone(), None, None);
        drop(host);
        assert!(
            retained.upgrade().is_some(),
            "a directly built launcher router lost its host"
        );
        drop(router);
        assert!(retained.upgrade().is_none());
    }

    #[tokio::test]
    async fn a_gone_installed_host_refuses_each_launcher_state() {
        let (_cfg, host) = host();
        let released = Arc::downgrade(&host);
        let router = installed_launcher_router(&host, None, None, None, None, None);
        drop(host);
        assert!(
            released.upgrade().is_none(),
            "the installed router kept the host"
        );

        for (method, path) in [
            ("POST", "/api/library/windows"),
            ("GET", "/api/library/windows"),
            ("GET", "/api/library/workspaces"),
            ("GET", "/api/library/command-capabilities/missing"),
        ] {
            assert_stopped(&router, method, path).await;
        }
    }

    #[tokio::test]
    async fn a_gone_installed_host_precedes_the_surface_bearer_refusal() {
        let (_cfg, host) = host();
        let released = Arc::downgrade(&host);
        let router = installed_launcher_router(
            &host,
            Some(Arc::new(RwLock::new("launcher-secret".into()))),
            None,
            None,
            None,
            None,
        );
        drop(host);
        assert!(
            released.upgrade().is_none(),
            "the installed router kept the host"
        );
        assert_stopped(&router, "GET", "/api/library/local-color").await;
    }
}

#[cfg(test)]
mod devserver_route_tests {
    //! The devserver route gate semantics, exercised over a fake registry: list
    //! is uniform (empty without a registry, no `serve_addr` gate); mutations are
    //! `require_mutable` first (403 read-only) then registry-keyed (404 absent /
    //! missing id, 400 on rejection); the token is never echoed back.
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex, OnceLock};

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use chan_library::allocate_workspace_prefix;
    use chan_library::windows::WindowRegistry;
    use chan_workspace::Library;
    use tower::ServiceExt;

    use super::launcher_router;
    use crate::route_authority::test_support::Caller;
    use crate::{
        DevserverEntry, DevserverInput, DevserverRegistry, DevserverStatus, LocalColorStore,
        LocalThemeStore, WorkspaceHost,
    };

    /// An in-memory `DevserverRegistry` standing in for the desktop config so the
    /// route gates are exercised without a desktop. `add` echoes the input back as
    /// a stored row (rejecting the sentinel url `"bad"` to drive the 400 path);
    /// `update`/`remove` 404 (`Ok(None)`/`Ok(false)`) unless the id is present.
    #[derive(Default)]
    struct FakeRegistry {
        rows: Mutex<Vec<DevserverEntry>>,
    }

    impl FakeRegistry {
        fn seeded() -> Self {
            FakeRegistry {
                rows: Mutex::new(vec![DevserverEntry {
                    id: "ds1".into(),
                    url: "http://box.example.com:8787".into(),
                    host: "box.example.com".into(),
                    port: 8787,
                    label: "box".into(),
                    script: String::new(),
                    has_token: true,
                    library_id: None,
                    status: DevserverStatus::Disconnected,
                    pending_signin: false,
                    auto_hide_control: false,
                    os: "linux".into(),
                    pretty_name: Some("Debian GNU/Linux 12".into()),
                    gateway_id: None,
                    gateway_url: String::new(),
                    shared: false,
                    native_trust_required: false,
                    rows_hidden: false,
                    connection_health: None,
                }]),
            }
        }
    }

    impl DevserverRegistry for FakeRegistry {
        fn list(&self) -> Vec<DevserverEntry> {
            self.rows.lock().unwrap().clone()
        }
        fn add(&self, input: DevserverInput) -> Result<DevserverEntry, String> {
            if input.host == "bad" {
                return Err("rejected host".into());
            }
            let entry = DevserverEntry {
                id: "ds-new".into(),
                url: input
                    .url
                    .clone()
                    .unwrap_or_else(|| format!("http://{}:{}", input.host, input.port)),
                host: input.host,
                port: input.port,
                label: input.label.unwrap_or_default(),
                script: input.script.unwrap_or_default(),
                has_token: input.token.is_some(),
                library_id: None,
                status: DevserverStatus::Disconnected,
                pending_signin: false,
                auto_hide_control: input.auto_hide_control,
                os: String::new(),
                pretty_name: None,
                gateway_id: None,
                gateway_url: String::new(),
                shared: false,
                native_trust_required: false,
                rows_hidden: false,
                connection_health: None,
            };
            self.rows.lock().unwrap().push(entry.clone());
            Ok(entry)
        }
        fn update(
            &self,
            id: &str,
            input: DevserverInput,
        ) -> Result<Option<DevserverEntry>, String> {
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.iter_mut().find(|r| r.id == id) else {
                return Ok(None);
            };
            row.host = input.host;
            row.port = input.port;
            row.url = input
                .url
                .clone()
                .unwrap_or_else(|| format!("http://{}:{}", row.host, row.port));
            row.auto_hide_control = input.auto_hide_control;
            if let Some(label) = input.label {
                row.label = label;
            }
            if input.token.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                row.has_token = true;
            } else if input.clear_token {
                row.has_token = false;
            }
            Ok(Some(row.clone()))
        }
        fn remove(&self, id: &str) -> Result<bool, String> {
            let mut rows = self.rows.lock().unwrap();
            let before = rows.len();
            rows.retain(|r| r.id != id);
            Ok(rows.len() != before)
        }
    }

    /// A launcher router over an empty host with the given registry installed (or
    /// none). `mutable` Some → a loopback surface with a bound `serve_addr` (the
    /// mutation gate opens); None → the read-only surface. The bearer is `None`,
    /// leaving the data surface public so tests need no header.
    fn router_with(registry: Option<Arc<dyn DevserverRegistry>>, mutable: bool) -> axum::Router {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open_at(dir.path().join("config.toml")).unwrap();
        // The router never reads the config file again; leak the dir so the path
        // the Library holds stays valid for the (short) test body.
        std::mem::forget(dir);
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        if let Some(reg) = registry {
            host.install_devserver_registry(reg);
        }
        let serve_addr = mutable.then(|| {
            let cell = OnceLock::new();
            let _ = cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap());
            Arc::new(cell)
        });
        launcher_router(host, None, serve_addr)
    }

    async fn request(
        router: &axum::Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        request_as(router, Caller::Local, method, uri, body).await
    }

    /// [`request`] as `caller`. These routers carry no bearer, so a local
    /// caller presents nothing.
    async fn request_as(
        router: &axum::Router,
        caller: Caller,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = caller.stamp(Request::builder().method(method).uri(uri), None);
        let body = if let Some(b) = body {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        } else {
            Body::empty()
        };
        let response = router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[cfg(unix)]
    pub(super) fn hold_foreign_lock(
        lib: &Library,
        root: &std::path::Path,
    ) -> chan_workspace::lock::WorkspaceLock {
        let paths = lib.workspace_paths_for(root).expect("workspace paths");
        let lock = chan_workspace::lock::WorkspaceLock::acquire(&paths.lock, root).expect("lock");
        let record = chan_workspace::lock::LockRecord {
            pid: 1,
            path: root
                .canonicalize()
                .unwrap_or_else(|_| root.to_path_buf())
                .to_string_lossy()
                .into_owned(),
            started_at: "2000-01-01T00:00:00Z".to_string(),
        };
        std::fs::write(
            paths.lock.join("writer.lock"),
            serde_json::to_vec(&record).expect("record json"),
        )
        .expect("write foreign lock record");
        lock
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_list_reports_foreign_locked_rows() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib.clone(), crate::route_builder()));
        let _foreign = hold_foreign_lock(&lib, root.path());
        let router = launcher_router(host.clone(), None, None);

        let (status, body) = request(&router, "GET", "/api/library/workspaces", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[0]["status"], "locked");
        assert_eq!(body[0]["on"], false);
        assert_eq!(
            body[0]["library_id"],
            serde_json::json!(host.library_id().to_string())
        );
    }

    // A failed probe must remain distinct from an observed holder on the wire,
    // where launcher clients obtain both the state and its diagnostic.
    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_list_distinguishes_unknown_from_foreign_locked_rows() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib.clone(), crate::route_builder()));
        let blocker = lib
            .workspace_paths_for(root.path())
            .unwrap()
            .lock
            .join("writer.lock");
        std::fs::create_dir_all(&blocker).unwrap();
        let router = launcher_router(host, None, None);

        let (status, unknown) = request(&router, "GET", "/api/library/workspaces", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(unknown[0]["status"], "unknown");
        assert_eq!(unknown[0]["on"], false);
        assert!(unknown[0]["error"]
            .as_str()
            .unwrap()
            .contains("writer.lock"));

        std::fs::remove_dir(&blocker).unwrap();
        let _foreign = hold_foreign_lock(&lib, root.path());
        let (status, locked) = request(&router, "GET", "/api/library/workspaces", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(locked[0]["status"], "locked");
        assert_eq!(locked[0]["on"], false);
        assert!(locked[0]["error"].is_null());
        assert_eq!(unknown[0]["workspace_id"], locked[0]["workspace_id"]);
    }

    /// A row list with the fields a live writer-lock probe decides removed.
    #[cfg(unix)]
    fn without_live_fields(rows: &serde_json::Value) -> serde_json::Value {
        let mut rows = rows.clone();
        for row in rows.as_array_mut().expect("array of rows") {
            let row = row.as_object_mut().expect("row object");
            for field in ["status", "error", "on"] {
                row.remove(field);
            }
        }
        rows
    }

    /// With no devserver feed attached the route serves exactly the rows the
    /// local builder builds, and the comparison rests on ONE snapshot of the
    /// lock state rather than two.
    ///
    /// Each row's `status`, `error` and `on` come from a live writer-lock
    /// probe, so two calls are two independent observations and can
    /// legitimately differ: under file descriptor pressure one probe can fail
    /// to open a lock file that the other opened. So every field a probe does
    /// not decide is compared between the route and the builder, and the live
    /// fields are asserted once, on the route's own snapshot.
    #[cfg(unix)]
    #[tokio::test]
    async fn scoped_local_rows_match_the_workspaces_route() {
        let cfg = tempfile::tempdir().unwrap();
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root_a.path()).unwrap();
        lib.register_workspace(root_b.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib.clone(), crate::route_builder()));
        // Hold a foreign lock on one root so the snapshot is a mixed-status
        // list (`locked` + `stopped`), not a uniform one.
        let foreign = hold_foreign_lock(&lib, root_a.path());
        let router = launcher_router(host.clone(), None, None);

        let (status, route_rows) = request(&router, "GET", "/api/library/workspaces", None).await;
        assert_eq!(status, StatusCode::OK);
        // Release the holder between observations so comparing live status
        // fields fails deterministically, even without descriptor pressure.
        drop(foreign);
        let scoped_rows = serde_json::to_value(super::scoped_local_workspaces(&host)).unwrap();

        // Everything a lock probe does not decide must agree exactly.
        assert_eq!(
            without_live_fields(&route_rows),
            without_live_fields(&scoped_rows)
        );

        // The live observation, asserted once on one snapshot. The fixture
        // must be a mixed-status list, or the comparison above could pass over
        // two uniform ones. Each row's error is printed so that a failure
        // names its cause, including a probe that could not open a lock file.
        let rows = route_rows.as_array().expect("array of rows");
        assert_eq!(rows.len(), 2);
        let observed: Vec<(&str, &serde_json::Value)> = rows
            .iter()
            .map(|r| (r["status"].as_str().unwrap(), &r["error"]))
            .collect();
        let statuses: Vec<&str> = observed.iter().map(|(s, _)| *s).collect();
        assert!(
            statuses.contains(&"locked") && statuses.contains(&"stopped"),
            "the snapshot must hold one locked and one stopped row: {observed:?}"
        );
    }

    /// A mutable (loopback) launcher router over a real host, plus the host
    /// itself: `add` and `on` both require a bound serve address. Unix-only
    /// with the tests that build on it, so the windows-gnu arm does not carry
    /// an unused fixture.
    #[cfg(unix)]
    fn mutable_router(lib: Library) -> (Arc<WorkspaceHost>, axum::Router) {
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        let cell = OnceLock::new();
        let _ = cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap());
        let router = launcher_router(host.clone(), None, Some(Arc::new(cell)));
        (host, router)
    }

    /// Add records the on row through the host's publication use. The row is
    /// persisted before the answer, and a later removal clears that same row.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn launcher_add_saves_on_before_a_later_removal() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let (host, router) = mutable_router(lib);
        let store = cfg.path().join("workspaces.json");
        let overlay = Arc::new(chan_library::WorkspaceOverlay::open(store.clone()));
        host.install_workspace_overlay(overlay.clone());
        let body = serde_json::json!({ "path": root.path().to_string_lossy() }).to_string();

        let (status, answer) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "add: {answer}");
        let rows = host.library().list_workspaces();
        assert_eq!(rows.len(), 1, "add did not register one workspace");
        let stored = rows[0].root_path.to_string_lossy().into_owned();
        assert!(
            host.is_root_mounted(root.path()),
            "add did not publish the mount"
        );
        assert_eq!(
            overlay.on_paths(),
            vec![stored.clone()],
            "add did not save on"
        );
        assert_eq!(
            chan_library::WorkspaceOverlay::open(store.clone()).on_paths(),
            vec![stored],
            "add returned before its on row reached disk"
        );

        let id = allocate_workspace_prefix(root.path())
            .unwrap()
            .trim_start_matches('/')
            .to_string();
        let (status, answer) = request(
            &router,
            "DELETE",
            &format!("/api/library/workspaces/{id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "remove: {answer}");
        assert!(overlay.entries().is_empty(), "remove left add's on row");
        assert!(
            chan_library::WorkspaceOverlay::open(store)
                .entries()
                .is_empty(),
            "remove left add's persisted on row"
        );
    }

    /// On records the mounted row through the host's publication use rather
    /// than writing it after that use has ended.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn launcher_on_saves_on_before_a_later_removal() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = lib.register_workspace(root.path()).unwrap().root_path;
        let (host, router) = mutable_router(lib);
        let store = cfg.path().join("workspaces.json");
        let overlay = Arc::new(chan_library::WorkspaceOverlay::open(store.clone()));
        overlay.set(&stored.to_string_lossy(), false);
        host.install_workspace_overlay(overlay.clone());
        let id = allocate_workspace_prefix(root.path())
            .unwrap()
            .trim_start_matches('/')
            .to_string();

        let (status, answer) = request(
            &router,
            "POST",
            &format!("/api/library/workspaces/{id}/on"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on: {answer}");
        assert!(
            host.is_root_mounted(root.path()),
            "on did not publish the mount"
        );
        let stored = stored.to_string_lossy().into_owned();
        assert_eq!(
            overlay.on_paths(),
            vec![stored.clone()],
            "on did not save on"
        );
        assert_eq!(
            chan_library::WorkspaceOverlay::open(store.clone()).on_paths(),
            vec![stored],
            "on returned before its on row reached disk"
        );

        let (status, answer) = request(
            &router,
            "DELETE",
            &format!("/api/library/workspaces/{id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "remove: {answer}");
        assert!(overlay.entries().is_empty(), "remove left on's row");
        assert!(
            chan_library::WorkspaceOverlay::open(store)
                .entries()
                .is_empty(),
            "remove left on's persisted row"
        );
    }

    /// [`mutable_router`] over a library whose last registration is `hung`,
    /// so it comes first in the registry's list, with an overlay and a window
    /// registry installed and a window and an off row recorded for `hung`.
    #[cfg(unix)]
    fn router_beside_a_hung_root(
        cfg: &std::path::Path,
        registered: &[&std::path::Path],
        hung: &std::path::Path,
    ) -> (Arc<WorkspaceHost>, axum::Router) {
        let lib = Library::open_at(cfg.join("config.toml")).unwrap();
        for root in registered {
            lib.register_workspace(root).unwrap();
        }
        lib.register_workspace(hung).unwrap();
        let hung_key = chan_workspace::paths::canonicalize_normalized(hung);
        assert_eq!(
            lib.list_workspaces()[0].root_path,
            hung_key,
            "fixture: the latest registration is not first in the registry"
        );
        let (host, router) = mutable_router(lib);
        host.install_workspace_overlay(Arc::new(chan_library::WorkspaceOverlay::open(
            cfg.join("workspaces.json"),
        )));
        host.install_window_registry(
            Arc::new(WindowRegistry::open(cfg.join("windows.json"))),
            "lib-test".into(),
        );
        host.workspace_overlay()
            .unwrap()
            .set(&hung_key.to_string_lossy(), false);
        host.mint_window(
            chan_library::windows::WindowKind::Workspace,
            Some(hung_key.to_string_lossy().into_owned()),
        )
        .unwrap();
        (host, router)
    }

    /// The launcher's on, off and remove routes for one registered root answer
    /// while another registered root's filesystem hangs.
    ///
    /// The hung root comes first in the registry's list and has an off row
    /// and a window record, so resolving the other root's id, the removal's
    /// window discard and its unregister all meet it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn launcher_on_off_and_remove_answer_while_another_root_hangs() {
        use crate::devserver::hung_root_support::completes_beside;
        let cfg = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let hung = tempfile::tempdir().unwrap();
        let (host, router) = router_beside_a_hung_root(cfg.path(), &[other.path()], hung.path());
        let id = allocate_workspace_prefix(other.path())
            .unwrap()
            .trim_start_matches('/')
            .to_string();
        let other_key = chan_workspace::paths::canonicalize_normalized(other.path());

        let stall = chan_workspace::paths::root_stall::stall(hung.path());
        for (method, uri, expected) in [
            (
                "POST",
                format!("/api/library/workspaces/{id}/on"),
                StatusCode::OK,
            ),
            (
                "POST",
                format!("/api/library/workspaces/{id}/off"),
                StatusCode::NO_CONTENT,
            ),
            (
                "DELETE",
                format!("/api/library/workspaces/{id}"),
                StatusCode::NO_CONTENT,
            ),
        ] {
            let route = router.clone();
            let what = format!("{method} {uri} for another root");
            let (status, body) = completes_beside(&stall, &what, async move {
                request(&route, method, &uri, None).await
            })
            .await;
            assert_eq!(status, expected, "{what}: {body}");
        }
        assert!(
            !host
                .library()
                .list_workspaces()
                .iter()
                .any(|row| row.root_path == other_key),
            "the removed root is still registered"
        );
    }

    /// The launcher's add of a new root answers while another registered
    /// root's filesystem hangs, and a registered root's on route is not held
    /// up behind that registration.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn launcher_add_of_a_new_root_answers_while_another_root_hangs() {
        use crate::devserver::hung_root_support::completes_beside;
        let cfg = tempfile::tempdir().unwrap();
        let registered = tempfile::tempdir().unwrap();
        let hung = tempfile::tempdir().unwrap();
        let fresh = tempfile::tempdir().unwrap();
        let (host, router) =
            router_beside_a_hung_root(cfg.path(), &[registered.path()], hung.path());
        let registered_id = allocate_workspace_prefix(registered.path())
            .unwrap()
            .trim_start_matches('/')
            .to_string();

        let stall = chan_workspace::paths::root_stall::stall(hung.path());
        let adding = router.clone();
        let body = serde_json::json!({ "path": fresh.path().to_string_lossy() }).to_string();
        let add = tokio::spawn(async move {
            request(&adding, "POST", "/api/library/workspaces", Some(&body)).await
        });
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(10)),
            "fixture: registering a new root never consulted the hung root"
        );

        let turning_on = router.clone();
        let (status, body) = completes_beside(
            &stall,
            "the on route of a registered root while a new root registers",
            async move {
                request(
                    &turning_on,
                    "POST",
                    &format!("/api/library/workspaces/{registered_id}/on"),
                    None,
                )
                .await
            },
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on: {body}");

        let (status, body) = completes_beside(&stall, "adding a new root", async move {
            add.await.expect("add task")
        })
        .await;
        assert_eq!(status, StatusCode::OK, "add: {body}");
        assert!(
            host.is_root_mounted(fresh.path()),
            "the new root is not mounted"
        );
    }

    /// The launcher's list and the window feed answer while a registered
    /// root's filesystem hangs. The hung root comes first in the registry and
    /// has an off row and a window record, so building its list row and
    /// deciding whether its window is live both meet it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn launcher_list_and_window_feed_answer_while_another_root_hangs() {
        use crate::devserver::hung_root_support::completes_beside;
        let cfg = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let hung = tempfile::tempdir().unwrap();
        let (_host, router) = router_beside_a_hung_root(cfg.path(), &[other.path()], hung.path());

        let stall = chan_workspace::paths::root_stall::stall(hung.path());
        let listing = router.clone();
        let (status, rows) = completes_beside(&stall, "the launcher's list", async move {
            request(&listing, "GET", "/api/library/workspaces", None).await
        })
        .await;
        assert_eq!(status, StatusCode::OK, "list: {rows}");
        assert_eq!(rows.as_array().map(Vec::len), Some(2), "list: {rows}");
        let feeding = router.clone();
        let (status, feed) = completes_beside(&stall, "the window feed", async move {
            request(&feeding, "GET", "/api/library/windows", None).await
        })
        .await;
        assert_eq!(status, StatusCode::OK, "feed: {feed}");
    }

    /// The launcher's list answers while a root another process holds hangs:
    /// the probe behind that row's `locked` status classifies the holder from
    /// what its lock record and the registry row store, not from the root.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn launcher_list_answers_beside_a_hung_root_another_process_holds() {
        use crate::devserver::hung_root_support::completes_beside;
        let cfg = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let hung = tempfile::tempdir().unwrap();
        let (host, router) = router_beside_a_hung_root(cfg.path(), &[other.path()], hung.path());
        let _foreign = hold_foreign_lock(host.library(), hung.path());
        let hung_path = chan_workspace::paths::canonicalize_normalized(hung.path())
            .to_string_lossy()
            .into_owned();

        let stall = chan_workspace::paths::root_stall::stall(hung.path());
        let listing = router.clone();
        let (status, rows) = completes_beside(&stall, "the launcher's list", async move {
            request(&listing, "GET", "/api/library/workspaces", None).await
        })
        .await;
        assert_eq!(status, StatusCode::OK, "list: {rows}");
        assert_eq!(rows.as_array().map(Vec::len), Some(2), "list: {rows}");
        let row = rows
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["path"] == hung_path.as_str()))
            .cloned()
            .unwrap_or_default();
        assert_eq!(row["status"], "locked", "the hung root's row: {rows}");
        assert_eq!(row["on"], false, "the hung root's row: {rows}");
    }

    /// A first mount holds at its workspace open after resolving the key;
    /// an existing mount holds at its root revalidation under the captured
    /// key. Both run on the blocking pool, so on a runtime with one worker
    /// another root's on route still answers beside each.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_mount_whose_root_hangs_after_its_key_holds_no_worker() {
        use crate::devserver::hung_root_support::{completes_beside, HEALTHY_ROOT_BOUND};
        let cfg = tempfile::tempdir().unwrap();
        let held = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(held.path()).unwrap();
        lib.register_workspace(other.path()).unwrap();
        let (host, router) = mutable_router(lib);
        let id = |root: &std::path::Path| {
            allocate_workspace_prefix(root)
                .unwrap()
                .trim_start_matches('/')
                .to_string()
        };
        let (held_on, other_on) = (
            format!("/api/library/workspaces/{}/on", id(held.path())),
            format!("/api/library/workspaces/{}/on", id(other.path())),
        );

        for (step, mounted, held_step) in [
            (
                "a first mount",
                false,
                chan_workspace::paths::root_stall::OPEN_WORKSPACE,
            ),
            (
                "a revalidation",
                true,
                chan_workspace::paths::root_stall::REVALIDATE_ROOT,
            ),
        ] {
            assert_eq!(
                host.is_root_mounted(held.path()),
                mounted,
                "fixture: {step}"
            );
            let stall =
                chan_workspace::paths::root_stall::stall_matching(held.path(), &[held_step]);
            let mounting = router.clone();
            let route = held_on.clone();
            let held_request =
                tokio::spawn(async move { request(&mounting, "POST", &route, None).await });
            assert!(
                stall.wait_entered(std::time::Duration::from_secs(10)),
                "fixture: {step} never reached its root after the key"
            );
            let turning_on = router.clone();
            let route = other_on.clone();
            let (status, body) = completes_beside(
                &stall,
                &format!("another root's on route beside {step} held on its root"),
                async move { request(&turning_on, "POST", &route, None).await },
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{step}: other on: {body}");
            drop(stall);
            let (status, body) = tokio::time::timeout(HEALTHY_ROOT_BOUND, held_request)
                .await
                .expect("the held mount finishes once its root answers")
                .expect("on task");
            assert_eq!(status, StatusCode::OK, "{step}: held on: {body}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn add_by_an_alias_of_a_mounted_relinked_root_returns_its_row() {
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let parent = holder.path().join("parent");
        let root = parent.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let (host, router) = mutable_router(lib);
        let body = serde_json::json!({ "path": root }).to_string();
        let (status, first_row) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "first add: {first_row}");
        let stored = std::path::PathBuf::from(first_row["path"].as_str().unwrap());
        let prefix = super::registered_workspace_prefix(&stored).unwrap();
        let config = || super::tenant_config("127.0.0.1:8080".parse().unwrap(), &prefix);
        let first = host
            .open_or_get_registered_workspace_on(&stored, config())
            .await
            .expect("the first add mounted its row");

        // Mount before the relink so the live runtime retains its original key.
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &parent).unwrap();
        let alias = holder.path().join("alias");
        std::os::unix::fs::symlink(moved.join("ws"), &alias).unwrap();
        assert_ne!(stored.canonicalize().unwrap(), stored);
        assert_ne!(alias, stored);
        assert_eq!(
            alias.canonicalize().unwrap(),
            stored.canonicalize().unwrap()
        );

        let body = serde_json::json!({ "path": alias }).to_string();
        let (status, added) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        eprintln!("alias add answered {status}: {added}");

        // Registration resolves this spelling to the existing row; opening
        // that row must preserve the tenant rather than acquire its lock again.
        let registered = host.library().list_workspaces();
        assert_eq!(registered.len(), 1, "the alias registered another row");
        assert_eq!(registered[0].root_path, stored);
        let handed = host
            .open_or_get_registered_workspace_on(&registered[0].root_path, config())
            .await
            .expect("the stored root hands back the mounted workspace");
        assert_eq!(handed.prefix, first.prefix);
        assert_eq!(handed.handle.token, first.handle.token);
        assert_eq!(host.mounted_prefixes().unwrap(), vec![prefix]);
        eprintln!("stored-root open returned the original prefix and tenant token");
        host.shutdown_all().await.unwrap();

        assert_ne!(
            added["error"],
            "This workspace is open in another chan process. Quit it and try again.",
            "this process holds the mounted workspace: alias add answered {status}: {added}"
        );
        assert_eq!(status, StatusCode::OK, "alias add: {added}");
        assert_eq!(added["workspace_id"], first_row["workspace_id"]);
        assert_eq!(added["path"], first_row["path"]);
        assert_eq!(added["on"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn add_by_an_alias_of_an_unmounted_root_preserves_its_tenant() {
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let root = holder.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let alias = holder.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let registered = lib.register_workspace(&root).unwrap();
        let stored = registered.root_path;
        assert_eq!(alias.canonicalize().unwrap(), stored);
        assert_ne!(alias, stored);
        let prefix = super::registered_workspace_prefix(&stored).unwrap();
        let (host, router) = mutable_router(lib);
        assert!(host.mounted_prefixes().unwrap().is_empty());

        let body = serde_json::json!({ "path": alias }).to_string();
        let (status, added) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "alias add: {added}");
        assert_eq!(added["path"], stored.to_string_lossy().as_ref());
        assert_eq!(added["workspace_id"], prefix.trim_start_matches('/'));
        assert_eq!(host.library().list_workspaces().len(), 1);
        assert_eq!(host.mounted_prefixes().unwrap(), vec![prefix.clone()]);
        let first_token = std::cell::OnceCell::new();
        assert!(host.any_tenant_token(|token| {
            first_token.set(token.to_owned()).unwrap();
            true
        }));

        let handed = host
            .open_or_get_registered_workspace_on(
                &stored,
                super::tenant_config("127.0.0.1:8080".parse().unwrap(), &prefix),
            )
            .await;
        eprintln!(
            "unmounted alias add answered {status}; stored-root open: {:?}",
            handed.as_ref().map(|hosted| &hosted.prefix)
        );
        let prefixes = host.mounted_prefixes().unwrap();
        host.shutdown_all().await.unwrap();

        let handed = handed.expect("the stored root hands back the alias add's tenant");
        assert_eq!(handed.prefix, prefix);
        assert_eq!(handed.handle.token, first_token.into_inner());
        assert_eq!(prefixes, vec![prefix]);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_by_an_alias_of_a_stalled_relinked_root_mounts_an_appended_row() {
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let parent = holder.path().join("parent");
        let root = parent.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let (host, router) = mutable_router(lib);
        let body = serde_json::json!({ "path": root }).to_string();
        let (status, first) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "first add: {first}");
        let stored = std::path::PathBuf::from(first["path"].as_str().unwrap());
        assert_eq!(stored.canonicalize().unwrap(), stored);
        let first_prefix = super::registered_workspace_prefix(&stored).unwrap();
        assert_eq!(host.mounted_prefixes().unwrap(), vec![first_prefix.clone()]);

        // Install before the relink so only the stored spelling is held;
        // lookups through the alias must still reach the moved directory.
        let stall = chan_workspace::paths::root_stall::stall(stored.clone());
        let moved = holder.path().join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &parent).unwrap();
        let alias = holder.path().join("alias");
        std::os::unix::fs::symlink(moved.join("ws"), &alias).unwrap();
        let canonical = alias.canonicalize().unwrap();
        assert_ne!(canonical, stored);
        let second_prefix = super::registered_workspace_prefix(&canonical).unwrap();

        let body = serde_json::json!({ "path": alias }).to_string();
        let asked = std::time::Instant::now();
        let (status, added) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        let waited = asked.elapsed();
        let rows = host.library().list_workspaces();
        let mut mounted = host.mounted_prefixes().unwrap();
        let held = stall.entered();
        eprintln!(
            "stalled alias add: status={status} same_id={} on={} rows={} mounts={} held={held:?} elapsed={waited:?}",
            added["workspace_id"] == first["workspace_id"],
            added["on"],
            rows.len(),
            mounted.len(),
        );
        drop(stall);
        host.shutdown_all().await.unwrap();

        assert_eq!(status, StatusCode::OK, "alias add: {added}");
        assert_ne!(
            added["workspace_id"], first["workspace_id"],
            "the stalled probe must append a second row"
        );
        assert_eq!(added["workspace_id"], second_prefix.trim_start_matches('/'));
        assert_eq!(added["path"], canonical.to_string_lossy().as_ref());
        assert_eq!(added["on"], true);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.root_path == stored));
        assert!(rows.iter().any(|row| row.root_path == canonical));
        let mut expected_prefixes = vec![first_prefix, second_prefix];
        mounted.sort();
        expected_prefixes.sort();
        assert_eq!(mounted, expected_prefixes);
        assert_eq!(held, vec![format!("(no step) @ {}", stored.display())]);
    }

    /// A registered root whose path now resolves elsewhere (its parent was
    /// moved and a symlink put in its place), with a router over its
    /// library: the registry row still stores the path it was registered
    /// at, which is what the launcher lists, groups windows under and turns
    /// on, while the mounted runtime is keyed by where that path resolves.
    #[cfg(unix)]
    fn relinked_root_router(
        cfg: &std::path::Path,
        holder: &std::path::Path,
    ) -> (Arc<WorkspaceHost>, axum::Router, String) {
        let parent = holder.join("parent");
        std::fs::create_dir_all(parent.join("ws")).unwrap();
        let lib = Library::open_at(cfg.join("config.toml")).unwrap();
        lib.register_workspace(&parent.join("ws")).unwrap();
        let stored = lib.list_workspaces()[0].root_path.clone();
        let (host, router) = mutable_router(lib);
        host.install_window_registry(
            Arc::new(WindowRegistry::open(cfg.join("windows.json"))),
            "lib-test".into(),
        );
        let moved = holder.join("moved");
        std::fs::rename(&parent, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &parent).unwrap();
        let id = super::registered_workspace_prefix(&stored)
            .unwrap()
            .trim_start_matches('/')
            .to_string();
        (host, router, id)
    }

    /// A relinked root turned on from the launcher reads `running` with
    /// `on: true`, in the on route's answer and in the list, and a degraded
    /// state the health probe publishes for its mount shows on that row.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_relinked_root_turned_on_reads_running() {
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let (host, router, id) = relinked_root_router(cfg.path(), holder.path());

        let (status, row) = request(
            &router,
            "POST",
            &format!("/api/library/workspaces/{id}/on"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on: {row}");
        assert_eq!(
            row["status"], "running",
            "the relinked root's on answered: {row}"
        );
        assert_eq!(row["on"], true, "the relinked root's on answered: {row}");
        let (_, rows) = request(&router, "GET", "/api/library/workspaces", None).await;
        let listed = rows
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|listed| listed["workspace_id"] == id.as_str())
            })
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            listed["status"], "running",
            "the relinked root's list row: {rows}"
        );
        assert_eq!(listed["on"], true, "the relinked root's list row: {rows}");

        std::fs::rename(holder.path().join("moved"), holder.path().join("gone")).unwrap();
        let probing = Arc::clone(&host);
        tokio::task::spawn_blocking(move || probing.probe_mounted_roots())
            .await
            .unwrap();
        let (_, rows) = request(&router, "GET", "/api/library/workspaces", None).await;
        let listed = rows
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|listed| listed["workspace_id"] == id.as_str())
            })
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            listed["status"], "unavailable",
            "the probe's degraded state did not reach the relinked root's row: {rows}"
        );
    }

    /// A window opened in a relinked root through the launcher's path nests
    /// under that root's row: its record stores the path the row lists.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_window_opened_in_a_relinked_root_nests_under_its_row() {
        let cfg = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let (_host, router, id) = relinked_root_router(cfg.path(), holder.path());
        let (status, row) = request(
            &router,
            "POST",
            &format!("/api/library/workspaces/{id}/on"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on: {row}");

        let body = serde_json::json!({
            "kind": "workspace",
            "workspace_path": row["path"],
        })
        .to_string();
        let (status, record) = request(&router, "POST", "/api/library/windows", Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "mint: {record}");
        assert_eq!(
            record["workspace_path"], row["path"],
            "the window does not nest under its workspace's row"
        );
        let (_, feed) = request(&router, "GET", "/api/library/windows", None).await;
        assert!(
            feed.to_string()
                .contains(record["window_id"].as_str().unwrap_or("-")),
            "the window is missing from the feed: {feed}"
        );
    }

    /// The launcher's add resolves and registers the requested root off the
    /// runtime, so adding a root that stopped answering holds no runtime
    /// worker while it waits: on a runtime with one worker, another root's
    /// on route still answers beside it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn launcher_add_of_a_hung_root_leaves_the_runtime_serving() {
        use crate::devserver::hung_root_support::{completes_beside, HEALTHY_ROOT_BOUND};
        let cfg = tempfile::tempdir().unwrap();
        let registered = tempfile::tempdir().unwrap();
        let hung = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(registered.path()).unwrap();
        let (host, router) = mutable_router(lib);
        let registered_id = allocate_workspace_prefix(registered.path())
            .unwrap()
            .trim_start_matches('/')
            .to_string();

        let stall = chan_workspace::paths::root_stall::stall(hung.path());
        let adding = router.clone();
        let body = serde_json::json!({ "path": hung.path().to_string_lossy() }).to_string();
        let add = tokio::spawn(async move {
            request(&adding, "POST", "/api/library/workspaces", Some(&body)).await
        });
        assert!(
            stall.wait_entered(std::time::Duration::from_secs(10)),
            "fixture: the add never reached its root"
        );

        let turning_on = router.clone();
        let (status, body) = completes_beside(
            &stall,
            "the on route of a registered root beside the add of a hung root",
            async move {
                request(
                    &turning_on,
                    "POST",
                    &format!("/api/library/workspaces/{registered_id}/on"),
                    None,
                )
                .await
            },
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on: {body}");

        drop(stall);
        let (status, body) = tokio::time::timeout(HEALTHY_ROOT_BOUND, add)
            .await
            .expect("the add finishes once its root answers")
            .expect("add task");
        assert_eq!(status, StatusCode::OK, "add: {body}");
        assert!(
            host.is_root_mounted(hung.path()),
            "the added root is not mounted"
        );
    }

    /// The launcher's add and on share the devserver mount's bound, counted
    /// from the request's start, over everything they ask of the root.
    ///
    /// These run on a paused clock, which moves only when a test advances it:
    /// a blocking task holds tokio's auto-advance off while it is outstanding,
    /// and a call held on the root keeps one outstanding. So the bound expires
    /// when the test says and at no other time, and the one real-clock bound,
    /// the hang guard, only decides how soon a request that never answers is
    /// reported.
    #[cfg(unix)]
    mod mount_bound {
        use std::cell::RefCell;
        use std::future::Future;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::mpsc::RecvTimeoutError;
        use std::time::{Duration, Instant};

        use chan_workspace::paths::root_stall::{self, RootStall};

        use super::super::registration_probe;
        use super::*;

        /// The bound, written out so that moving it is a deliberate edit here.
        const MOUNT_BOUND: Duration = Duration::from_secs(60);
        const JUST_SHORT: Duration = Duration::from_millis(1);
        pub(super) const STILL_RELEASING: &str = "workspace is still releasing; retry";

        /// How long a scenario may go with neither it nor a request it sent
        /// polled before it counts as hung. It bounds one wait, not the
        /// scenario: each step of a request, a blocking call returning or a
        /// task it waits on ending, polls it again, so a loaded host that
        /// stretches every step never adds the steps up here. A request that
        /// waits for good on a call the root holds, on a clock only the test
        /// moves, is not polled again and ends here, red and not hung. The
        /// runtime's own wakes do not count: on a paused clock its timer
        /// driver still wakes it after each pending timer's distance in real
        /// time, with nothing to run.
        const HANG_GUARD: Duration = Duration::from_secs(60);

        thread_local! {
            /// The poll count of the scenario this thread runs, if it runs one.
            static PROGRESS: RefCell<Option<Arc<AtomicU64>>> = const { RefCell::new(None) };
        }

        /// `future`, each poll of which counts as progress of the scenario
        /// running on this thread.
        async fn counted<F: Future>(future: F) -> F::Output {
            tokio::pin!(future);
            std::future::poll_fn(|cx| {
                PROGRESS.with(|progress| {
                    if let Some(progress) = progress.borrow().as_ref() {
                        progress.fetch_add(1, Ordering::SeqCst);
                    }
                });
                future.as_mut().poll(cx)
            })
            .await
        }

        /// Run `scenario` on a current-thread runtime whose clock starts
        /// paused, on a thread of its own, and panic naming `what` and the
        /// calls `stall` holds once a whole [`HANG_GUARD`] of real time has
        /// passed with neither the scenario nor a request it sent polled. The
        /// stall goes before the thread is joined: dropping the scenario's
        /// runtime waits for its blocking tasks, and a held call is one.
        fn on_a_paused_clock(
            stall: Arc<RootStall>,
            what: &str,
            scenario: impl Future<Output = ()> + Send + 'static,
        ) {
            let progress = Arc::new(AtomicU64::new(0));
            let polls = Arc::clone(&progress);
            let (done, finished) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                // The runtime has one thread, this one, so every task it
                // polls sees this count.
                PROGRESS.with(|progress| *progress.borrow_mut() = Some(polls));
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(true)
                    .build()
                    .expect("paused runtime");
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    runtime.block_on(counted(scenario))
                }));
                let _ = done.send(outcome);
            });
            let mut seen = progress.load(Ordering::SeqCst);
            let outcome = loop {
                match finished.recv_timeout(HANG_GUARD) {
                    Ok(outcome) => break outcome,
                    Err(RecvTimeoutError::Disconnected) => {
                        panic!("{what} ended without an outcome")
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        let now = progress.load(Ordering::SeqCst);
                        assert_ne!(
                            now,
                            seen,
                            "{what} did not finish: neither it nor a request it sent was \
                             polled for {HANG_GUARD:?}; calls held on the root: {:#?}",
                            stall.entered()
                        );
                        seen = now;
                    }
                }
            };
            drop(stall);
            worker.join().expect("scenario thread");
            if let Err(panic) = outcome {
                std::panic::resume_unwind(panic);
            }
        }

        /// Wait until `calls` calls on the root have reached the stall,
        /// watching from a blocking thread so the runtime's one thread keeps
        /// serving `request`, which makes them; panic naming `what` when
        /// `request` answers first. The wait has no deadline of its own: a
        /// request that never gets there is not polled again, and the
        /// fixture's [`HANG_GUARD`] reports it.
        async fn held<T: std::fmt::Debug>(
            stall: &Arc<RootStall>,
            calls: usize,
            request: &mut tokio::task::JoinHandle<T>,
            what: &str,
        ) {
            // Weak, so the watch of a scenario that failed ends once the
            // fixture drops the stall, and the runtime can wind down.
            let watched = Arc::downgrade(stall);
            let reached = tokio::task::spawn_blocking(move || {
                while let Some(stall) = watched.upgrade() {
                    if stall.entered().len() >= calls {
                        return;
                    }
                    drop(stall);
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            tokio::select! {
                reached = reached => reached.expect("wait task"),
                answer = request => {
                    panic!("{what} answered before its call on the root was held: {answer:?}")
                }
            }
        }

        /// Let the calls `stall` holds go, one round at a time, until the call
        /// it holds is the open's; false when none has come within ten seconds.
        fn release_until_the_open_is_held(stall: &RootStall) -> bool {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let entered = stall.entered();
                if entered
                    .last()
                    .is_some_and(|chain| chain.contains("Library::open_workspace"))
                {
                    return true;
                }
                stall.release_held();
                while stall.entered().len() == entered.len() {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }

        /// Give the runtime room to fire a timer that is due and to run
        /// whatever it wakes.
        async fn settle() {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
        }

        /// One request through `router`: its status, its `Retry-After` and its
        /// JSON body. It owns its arguments, so a test can run it as a task of
        /// its own and watch whether it has answered, and its polls count as
        /// progress of the scenario that sends it.
        pub(super) async fn send(
            router: axum::Router,
            method: &'static str,
            uri: String,
            body: Option<String>,
        ) -> (StatusCode, Option<String>, serde_json::Value) {
            let mut req = Caller::Local.stamp(Request::builder().method(method).uri(uri), None);
            let body = match body {
                Some(body) => {
                    req = req.header(header::CONTENT_TYPE, "application/json");
                    Body::from(body)
                }
                None => Body::empty(),
            };
            let response = counted(router.oneshot(req.body(body).unwrap()))
                .await
                .unwrap();
            let status = response.status();
            let retry_after = response
                .headers()
                .get(header::RETRY_AFTER)
                .map(|value| value.to_str().unwrap().to_string());
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, retry_after, json)
        }

        pub(super) fn workspace_id(root: &Path) -> String {
            allocate_workspace_prefix(root)
                .unwrap()
                .trim_start_matches('/')
                .to_string()
        }

        /// The `error` of the launcher's row for the registered root `stored`.
        pub(super) async fn row_error(router: &axum::Router, stored: &Path) -> serde_json::Value {
            let (status, _, rows) = send(
                router.clone(),
                "GET",
                "/api/library/workspaces".into(),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "list: {rows}");
            let path = stored.to_string_lossy().into_owned();
            rows.as_array()
                .and_then(|rows| rows.iter().find(|row| row["path"] == path.as_str()))
                .map(|row| row["error"].clone())
                .unwrap_or_else(|| panic!("no row for {path}: {rows}"))
        }

        /// The off and the removal of the root at `id` answer, and the
        /// removal takes `stored` out of the registry.
        async fn off_and_removal_answer(
            host: &WorkspaceHost,
            router: &axum::Router,
            id: &str,
            stored: &Path,
        ) {
            let off = format!("/api/library/workspaces/{id}/off");
            let (status, _, body) = send(router.clone(), "POST", off, None).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "off: {body}");
            let removal = format!("/api/library/workspaces/{id}");
            let (status, _, body) = send(router.clone(), "DELETE", removal, None).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "removal: {body}");
            assert!(
                !host
                    .library()
                    .list_workspaces()
                    .iter()
                    .any(|row| row.root_path == stored),
                "the removed root is still registered"
            );
        }

        fn refusal_naming(root: &Path) -> String {
            format!(
                "mount timed out after 60 seconds: {} did not answer",
                root.display()
            )
        }

        /// An on whose root answers its key and then hangs in its open is
        /// refused at the bound with the root's name, and gives the root's
        /// lock back: the off and the removal of that root answer after it.
        #[test]
        fn a_launcher_on_whose_open_hangs_answers_at_the_mount_bound() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let stored = lib.register_workspace(root.path()).unwrap().root_path;
            let id = workspace_id(root.path());
            let stall = Arc::new(root_stall::stall_matching(
                root.path(),
                &[root_stall::OPEN_WORKSPACE],
            ));
            let open = Arc::clone(&stall);
            on_a_paused_clock(stall, "an on whose open hangs", async move {
                let (host, router) = mutable_router(lib);
                let mut on = tokio::spawn(send(
                    router.clone(),
                    "POST",
                    format!("/api/library/workspaces/{id}/on"),
                    None,
                ));
                held(&open, 1, &mut on, "fixture: the on").await;
                tokio::time::advance(MOUNT_BOUND - JUST_SHORT).await;
                settle().await;
                assert!(!on.is_finished(), "the on answered before the mount bound");
                tokio::time::advance(JUST_SHORT).await;
                let (status, retry_after, body) = on.await.expect("on task");
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "on: {body}");
                assert_eq!(body["error"], refusal_naming(&stored));
                assert_eq!(retry_after, None, "nothing says when the root will answer");
                assert_eq!(row_error(&router, &stored).await, STILL_RELEASING);
                off_and_removal_answer(&host, &router, &id, &stored).await;
            });
        }

        /// An add is refused at one bound counted from its start, whichever
        /// of its steps the time goes to: here half goes to its registration
        /// and the rest to its open, which hangs. The off and the removal of
        /// the root answer after it.
        #[test]
        fn a_launcher_add_answers_at_one_bound_from_its_start() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let requested: PathBuf = root.path().to_path_buf();
            let stored = chan_workspace::paths::canonicalize_normalized(root.path());
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let id = workspace_id(root.path());
            let stall = Arc::new(root_stall::stall_matching(
                root.path(),
                &[root_stall::REGISTER_WORKSPACE, root_stall::OPEN_WORKSPACE],
            ));
            let steps = Arc::clone(&stall);
            on_a_paused_clock(stall, "an add whose steps hang", async move {
                let (host, router) = mutable_router(lib);
                let body = serde_json::json!({ "path": requested.to_string_lossy() }).to_string();
                let mut add = tokio::spawn(send(
                    router.clone(),
                    "POST",
                    "/api/library/workspaces".into(),
                    Some(body),
                ));
                held(&steps, 1, &mut add, "fixture: the add").await;
                assert!(
                    steps.entered()[0].contains("register_workspace_with_name"),
                    "fixture: the first held call is not the registration: {:#?}",
                    steps.entered()
                );
                tokio::time::advance(MOUNT_BOUND / 2).await;
                let releasing = Arc::clone(&steps);
                assert!(
                    tokio::task::spawn_blocking(move || release_until_the_open_is_held(&releasing))
                        .await
                        .expect("release task"),
                    "fixture: the add never reached its open: {:#?}",
                    steps.entered()
                );
                tokio::time::advance(MOUNT_BOUND / 2 - JUST_SHORT).await;
                settle().await;
                assert!(
                    !add.is_finished(),
                    "the add answered before the mount bound"
                );
                tokio::time::advance(JUST_SHORT).await;
                let (status, retry_after, body) = add.await.expect("add task");
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "add: {body}");
                assert_eq!(body["error"], refusal_naming(&requested));
                assert_eq!(retry_after, None, "nothing says when the root will answer");
                assert_eq!(row_error(&router, &stored).await, STILL_RELEASING);
                off_and_removal_answer(&host, &router, &id, &stored).await;
            });
        }

        #[test]
        fn a_launcher_add_beside_a_held_registration_answers_still_releasing() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let body = serde_json::json!({ "path": root.path().to_string_lossy() }).to_string();
            let stall = Arc::new(root_stall::stall_matching(
                root.path(),
                &[root_stall::REGISTER_WORKSPACE],
            ));
            let registration = Arc::clone(&stall);
            on_a_paused_clock(stall, "an add beside a held registration", async move {
                let (host, router) = mutable_router(lib);
                let mut first = tokio::spawn(send(
                    router.clone(),
                    "POST",
                    "/api/library/workspaces".into(),
                    Some(body.clone()),
                ));
                held(&registration, 1, &mut first, "fixture: the first add").await;
                let (pending, polled) = tokio::sync::oneshot::channel();
                let second = tokio::spawn(registration_probe::PENDING.scope(
                    std::cell::RefCell::new(Some(pending)),
                    send(
                        router.clone(),
                        "POST",
                        "/api/library/workspaces".into(),
                        Some(body.clone()),
                    ),
                ));
                let started = polled
                    .await
                    .expect("the second registration polled its wait");
                tokio::time::advance(Duration::from_secs(1) - JUST_SHORT).await;
                settle().await;
                assert!(
                    !second.is_finished(),
                    "the second add answered before the one-second release budget"
                );
                assert_eq!(
                    registration.entered().len(),
                    1,
                    "the second add started another registration"
                );
                tokio::time::advance(JUST_SHORT).await;
                let (status, retry_after, response) = second.await.unwrap();
                assert_eq!(started.elapsed(), Duration::from_secs(1));
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "add: {response}");
                assert_eq!(retry_after.as_deref(), Some("1"));
                assert_eq!(response, serde_json::json!({ "error": STILL_RELEASING }));
                assert!(
                    !first.is_finished(),
                    "the original registration did not remain held"
                );
                registration.release_held();
                let (status, _, response) = first.await.unwrap();
                assert_eq!(status, StatusCode::OK, "first add: {response}");
                let mut third = tokio::spawn(send(
                    router,
                    "POST",
                    "/api/library/workspaces".into(),
                    Some(body),
                ));
                held(&registration, 2, &mut third, "the next add").await;
                registration.release_held();
                let (status, _, response) = third.await.unwrap();
                assert_eq!(status, StatusCode::OK, "third add: {response}");
                host.close_workspace_for_root(root.path(), false)
                    .await
                    .unwrap();
            });
        }

        /// An on of a mounted root whose revalidation hangs is refused at the
        /// bound with the root's name, and gives the root's lock back: the off
        /// of that root answers after it, that the workspace is still
        /// releasing, since the revalidation still holds it at the close's
        /// bound, and so does its removal.
        #[test]
        fn a_launcher_on_whose_mounted_revalidation_hangs_answers_at_the_mount_bound() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let stored = lib.register_workspace(root.path()).unwrap().root_path;
            let id = workspace_id(root.path());
            let stall = Arc::new(root_stall::stall_matching(
                root.path(),
                &[root_stall::REVALIDATE_ROOT],
            ));
            let revalidation = Arc::clone(&stall);
            on_a_paused_clock(
                stall,
                "an on whose mounted revalidation hangs",
                async move {
                    let (_host, router) = mutable_router(lib);
                    let on_uri = format!("/api/library/workspaces/{id}/on");
                    let (status, _, body) =
                        send(router.clone(), "POST", on_uri.clone(), None).await;
                    assert_eq!(status, StatusCode::OK, "fixture: the mount: {body}");
                    assert!(
                        revalidation.entered().is_empty(),
                        "fixture: the mount met the held revalidation"
                    );
                    let mut on = tokio::spawn(send(router.clone(), "POST", on_uri, None));
                    held(&revalidation, 1, &mut on, "fixture: the on").await;
                    tokio::time::advance(MOUNT_BOUND - JUST_SHORT).await;
                    settle().await;
                    assert!(!on.is_finished(), "the on answered before the mount bound");
                    tokio::time::advance(JUST_SHORT).await;
                    let (status, retry_after, body) = on.await.expect("on task");
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "on: {body}");
                    assert_eq!(body["error"], refusal_naming(&stored));
                    assert_eq!(retry_after, None, "nothing says when the root will answer");
                    let off = format!("/api/library/workspaces/{id}/off");
                    // The off's close awaits its teardown on the runtime's
                    // clock, which stands still here: move it on, a second
                    // at a time, until the close's bound has passed.
                    let off = tokio::spawn(send(router.clone(), "POST", off, None));
                    for _ in 0..2000 {
                        if off.is_finished() {
                            break;
                        }
                        tokio::time::advance(Duration::from_secs(1)).await;
                        tokio::task::spawn_blocking(|| {
                            std::thread::sleep(Duration::from_millis(5))
                        })
                        .await
                        .expect("a pause in real time");
                    }
                    let (status, retry_after, body) = off.await.expect("off task");
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "off: {body}");
                    assert_eq!(retry_after.as_deref(), Some("1"), "off: {body}");
                    assert_eq!(body["error"], STILL_RELEASING);
                    let removal = format!("/api/library/workspaces/{id}");
                    let (status, _, body) = send(router.clone(), "DELETE", removal, None).await;
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "removal: {body}");
                    assert_eq!(body["error"], STILL_RELEASING);
                },
            );
        }
    }

    /// The launcher's add, on and delete of a root that an earlier call, whose
    /// caller left, still holds: they answer with the words the root's row
    /// reads and a retry time, the host's release budget.
    #[cfg(unix)]
    mod still_releasing {
        use std::path::Path;
        use std::time::Duration;

        use chan_workspace::paths::root_stall;

        use super::mount_bound::{row_error, send, workspace_id, STILL_RELEASING};
        use super::*;
        use crate::devserver::hung_root_support::{completes_beside, HEALTHY_ROOT_BOUND};

        /// Send `method` `uri` and leave it held in the root's open, as a
        /// client that goes away does, then send it again beside that open.
        /// Answers the second request and what the row of `stored` then reads.
        async fn again_beside_an_abandoned_open(
            router: &axum::Router,
            root: &Path,
            stored: &Path,
            method: &'static str,
            uri: String,
            body: Option<String>,
        ) -> (
            (StatusCode, Option<String>, serde_json::Value),
            serde_json::Value,
        ) {
            let stall = root_stall::stall_matching(root, &[root_stall::OPEN_WORKSPACE]);
            let first = tokio::spawn(send(router.clone(), method, uri.clone(), body.clone()));
            assert!(
                stall.wait_entered(HEALTHY_ROOT_BOUND),
                "fixture: the first request never reached the root's open"
            );
            first.abort();
            assert!(
                first.await.unwrap_err().is_cancelled(),
                "fixture: the first request answered"
            );
            let again = router.clone();
            let answer =
                completes_beside(&stall, "a request beside an abandoned open", async move {
                    send(again, method, uri, body).await
                })
                .await;
            let row = row_error(router, stored).await;
            (answer, row)
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_launcher_on_beside_an_abandoned_open_answers_still_releasing() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let stored = lib.register_workspace(root.path()).unwrap().root_path;
            let on = format!("/api/library/workspaces/{}/on", workspace_id(root.path()));
            let (_host, router) = mutable_router(lib);
            let ((status, retry_after, body), row) =
                again_beside_an_abandoned_open(&router, root.path(), &stored, "POST", on, None)
                    .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "on: {body}");
            assert_eq!(retry_after.as_deref(), Some("1"), "on: {body}");
            assert_eq!(body["error"], STILL_RELEASING);
            assert_eq!(row, body["error"], "the answer is not the row's words");
        }

        /// The launcher's off of a mounted workspace whose teardown is still
        /// held at the close's bound answers 503, a retry time and the words
        /// the row reads, with nothing mounted behind it. The off after it
        /// answers the same over the same row. Once the teardown returns the
        /// row clears, an off answers that nothing is left to do and an on
        /// mounts.
        ///
        /// The teardown is held by an on of the mounted root whose caller
        /// left in its revalidation: the check's clone keeps the workspace.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_launcher_off_whose_teardown_is_still_held_answers_still_releasing() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let stored = lib.register_workspace(root.path()).unwrap().root_path;
            let id = workspace_id(root.path());
            let on = format!("/api/library/workspaces/{id}/on");
            let off = format!("/api/library/workspaces/{id}/off");
            let (host, router) = mutable_router(lib);
            host.test_set_shutdown_release_budget(Duration::from_millis(200));
            let (status, _, body) = send(router.clone(), "POST", on.clone(), None).await;
            assert_eq!(status, StatusCode::OK, "fixture: the mount: {body}");
            let stall = root_stall::stall_matching(root.path(), &[root_stall::REVALIDATE_ROOT]);
            let abandoned = tokio::spawn(send(router.clone(), "POST", on.clone(), None));
            assert!(
                stall.wait_entered(HEALTHY_ROOT_BOUND),
                "fixture: the on never reached its revalidation"
            );
            abandoned.abort();
            assert!(
                abandoned.await.unwrap_err().is_cancelled(),
                "fixture: the on answered"
            );

            for attempt in ["the off", "the off after it"] {
                // The teardown stays held until the stall drops below, so
                // the off answers at its 200 ms budget or not at all; this
                // bound only decides how soon one that waits reports.
                let (status, retry_after, body) = tokio::time::timeout(
                    HEALTHY_ROOT_BOUND,
                    send(router.clone(), "POST", off.clone(), None),
                )
                .await
                .unwrap_or_else(|_| panic!("{attempt} did not answer at its bound"));
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{attempt}: {body}");
                assert_eq!(retry_after.as_deref(), Some("1"), "{attempt}: {body}");
                assert_eq!(body["error"], STILL_RELEASING, "{attempt}");
                assert_eq!(
                    row_error(&router, &stored).await,
                    body["error"],
                    "{attempt}: the answer is not the row's words"
                );
                assert!(
                    host.mounted_prefixes().unwrap().is_empty(),
                    "{attempt} left the workspace mounted"
                );
            }

            drop(stall);
            tokio::time::timeout(HEALTHY_ROOT_BOUND, async {
                while !row_error(&router, &stored).await.is_null() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the row did not clear once the teardown returned");
            let (status, _, body) = send(router.clone(), "POST", off, None).await;
            assert_eq!(
                status,
                StatusCode::NO_CONTENT,
                "an off after the teardown: {body}"
            );
            let (status, _, body) = send(router.clone(), "POST", on, None).await;
            assert_eq!(status, StatusCode::OK, "an on after the teardown: {body}");
            let close = host.close_workspace_for_root(root.path(), false).await;
            assert!(
                matches!(
                    &close,
                    Ok(_)
                        | Err(crate::Error::Core(
                            chan_workspace::ChanError::WorkspaceAlreadyOpen
                        ))
                ),
                "the final cleanup failed: {close:?}"
            );
            tokio::time::timeout(HEALTHY_ROOT_BOUND, async {
                loop {
                    let changed = host.library_change_notify();
                    let returned = changed.notified();
                    tokio::pin!(returned);
                    returned.as_mut().enable();
                    if !host.answer_root_still_releasing(&stored) {
                        break;
                    }
                    returned.await;
                }
            })
            .await
            .expect("the final cleanup's teardown did not return");
            assert!(
                host.mounted_prefixes().unwrap().is_empty(),
                "the final cleanup left the workspace mounted"
            );
            assert!(row_error(&router, &stored).await.is_null());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_launcher_add_beside_an_abandoned_open_answers_still_releasing() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let stored = chan_workspace::paths::canonicalize_normalized(root.path());
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let (_host, router) = mutable_router(lib);
            let body = serde_json::json!({ "path": root.path().to_string_lossy() }).to_string();
            let ((status, retry_after, body), row) = again_beside_an_abandoned_open(
                &router,
                root.path(),
                &stored,
                "POST",
                "/api/library/workspaces".into(),
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "add: {body}");
            assert_eq!(retry_after.as_deref(), Some("1"), "add: {body}");
            assert_eq!(body["error"], STILL_RELEASING);
            assert_eq!(row, body["error"], "the answer is not the row's words");
        }

        /// An on of a root whose registration is still outstanding, its
        /// caller gone, waits for that registry write inside the open's
        /// release budget and then answers as beside an abandoned open,
        /// having started no call of its own on the root.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_launcher_on_beside_an_abandoned_registration_answers_still_releasing() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let stored = lib.register_workspace(root.path()).unwrap().root_path;
            let on = format!("/api/library/workspaces/{}/on", workspace_id(root.path()));
            let (_host, router) = mutable_router(lib);
            let stall = root_stall::stall_matching(root.path(), &[root_stall::REGISTER_WORKSPACE]);
            let add = serde_json::json!({ "path": root.path().to_string_lossy() }).to_string();
            let first = tokio::spawn(send(
                router.clone(),
                "POST",
                "/api/library/workspaces".into(),
                Some(add),
            ));
            assert!(
                stall.wait_entered(HEALTHY_ROOT_BOUND),
                "fixture: the add never reached the root's registration"
            );
            first.abort();
            assert!(
                first.await.unwrap_err().is_cancelled(),
                "fixture: the add answered"
            );
            let again = router.clone();
            let (status, retry_after, body) = completes_beside(
                &stall,
                "an on beside an abandoned registration",
                async move { send(again, "POST", on, None).await },
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "on: {body}");
            assert_eq!(retry_after.as_deref(), Some("1"), "on: {body}");
            assert_eq!(body["error"], STILL_RELEASING);
            assert_eq!(
                row_error(&router, &stored).await,
                body["error"],
                "the answer is not the row's words"
            );
            assert_eq!(
                stall.entered().len(),
                1,
                "the on started a call on the root beside the held registration: {:?}",
                stall.entered()
            );
        }

        /// Send `first` and leave it held at the call `stall` holds on the
        /// root, as a client that goes away does, then send `delete` beside
        /// that call. Answers the delete and what the row of `stored` then
        /// reads.
        async fn delete_beside_an_abandoned_call(
            router: &axum::Router,
            stall: &root_stall::RootStall,
            stored: &Path,
            (method, uri): (&'static str, String),
            delete: String,
        ) -> (
            (StatusCode, Option<String>, serde_json::Value),
            serde_json::Value,
        ) {
            let first = tokio::spawn(send(router.clone(), method, uri, None));
            assert!(
                stall.wait_entered(HEALTHY_ROOT_BOUND),
                "fixture: the first request never reached the call held on its root"
            );
            first.abort();
            assert!(
                first.await.unwrap_err().is_cancelled(),
                "fixture: the first request answered"
            );
            let again = router.clone();
            let answer = completes_beside(stall, "a delete beside an abandoned call", async move {
                send(again, "DELETE", delete, None).await
            })
            .await;
            let row = row_error(router, stored).await;
            (answer, row)
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_launcher_delete_beside_an_abandoned_unregister_answers_still_releasing() {
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let stored = lib.register_workspace(root.path()).unwrap().root_path;
            let delete = format!("/api/library/workspaces/{}", workspace_id(root.path()));
            let (_host, router) = mutable_router(lib);
            // The first delete's unregister holds the root's registry-write
            // permit once its caller has gone; the second waits the release
            // budget for it.
            let stall =
                root_stall::stall_matching(root.path(), &[root_stall::UNREGISTER_WORKSPACE]);
            let ((status, retry_after, body), row) = delete_beside_an_abandoned_call(
                &router,
                &stall,
                &stored,
                ("DELETE", delete.clone()),
                delete,
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "delete: {body}");
            assert_eq!(retry_after.as_deref(), Some("1"), "delete: {body}");
            assert_eq!(body, serde_json::json!({ "error": STILL_RELEASING }));
            assert_eq!(row, body["error"], "the answer is not the row's words");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_launcher_delete_beside_an_abandoned_open_answers_still_releasing() {
            // The root check an open makes once it holds the workspace and its
            // writer lock: the on whose caller leaves there keeps both, and
            // the delete's unregister meets them.
            const CHECK: root_stall::Step = chan_library::ROOT_CHECK_STEP;
            let cfg = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
            let stored = lib.register_workspace(root.path()).unwrap().root_path;
            let id = workspace_id(root.path());
            let (_host, router) = mutable_router(lib);
            let stall = root_stall::stall_matching(root.path(), &[CHECK]);
            let ((status, retry_after, body), row) = delete_beside_an_abandoned_call(
                &router,
                &stall,
                &stored,
                ("POST", format!("/api/library/workspaces/{id}/on")),
                format!("/api/library/workspaces/{id}"),
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "delete: {body}");
            assert_eq!(retry_after.as_deref(), Some("1"), "delete: {body}");
            assert_eq!(body, serde_json::json!({ "error": STILL_RELEASING }));
            assert_eq!(row, body["error"], "the answer is not the row's words");
        }
    }

    // Unix-only: Windows refuses to delete a tree while the tenant holds
    // handles inside it, so the replacement cannot be staged there, and
    // `RootedFs::revalidate`'s non-unix arm has no inode check to observe.
    #[cfg(unix)]
    #[tokio::test]
    async fn add_answers_a_replaced_root_with_the_row_the_list_reports() {
        let cfg = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let (host, router) = mutable_router(lib);

        let body = serde_json::json!({ "path": root.to_string_lossy() }).to_string();
        let (status, mounted) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(mounted["status"], "running");
        assert_eq!(mounted["on"], true);

        // The root is replaced under the live tenant: same path, new inode.
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir(&root).unwrap();

        let (status, added) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "re-adding a registered root stays an idempotent registration"
        );
        let (status, rows) = request(&router, "GET", "/api/library/workspaces", None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = rows
            .as_array()
            .expect("array of rows")
            .iter()
            .find(|row| row["workspace_id"] == added["workspace_id"])
            .expect("the added workspace is listed");

        assert_eq!(
            added["status"], listed["status"],
            "add and list disagree on status"
        );
        assert_eq!(added["on"], listed["on"], "add and list disagree on on");
        assert_eq!(
            added["error"], listed["error"],
            "add and list disagree on error"
        );
        assert_eq!(added["status"], "unavailable");
        assert_eq!(
            added["on"], true,
            "a mounted-but-degraded row keeps the toggle on the action that helps"
        );
        let reason = added["error"]
            .as_str()
            .expect("a degraded row carries a reason");
        let stored = added["path"].as_str().expect("the row names its root");
        assert!(
            reason.starts_with(&format!("workspace root does not exist: {stored};")),
            "the reason must name the root the row lists ({stored}): {reason}"
        );

        // Nothing was torn down: the tenant and its live state are still
        // mounted for `off` to clear.
        assert!(host.is_root_mounted(&root), "add tore the tenant down");
    }

    /// The desktop's embedded host installs the launcher through
    /// `install_launcher_root_fallback`, which asks no mount admission, so its
    /// add and on mount as a surface with no stop of its own does.
    #[tokio::test]
    async fn a_surface_without_a_mount_admission_adds_and_turns_on() {
        let cfg = tempfile::tempdir().unwrap();
        let added = tempfile::tempdir().unwrap();
        let turned_on = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let stored = lib.register_workspace(turned_on.path()).unwrap().root_path;
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        let cell = OnceLock::new();
        let _ = cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap());
        crate::install_launcher_root_fallback(
            &host,
            Some(Arc::new(std::sync::RwLock::new(
                "launcher-token".to_string(),
            ))),
            Some(Arc::new(cell)),
        );
        let router = host.clone().router();
        let send = |uri: String, body: String| {
            router.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer launcher-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        let add = send(
            "/api/library/workspaces".into(),
            serde_json::json!({"path": added.path()}).to_string(),
        )
        .await
        .unwrap();
        assert_eq!(add.status(), StatusCode::OK, "the add was not answered");
        assert!(
            host.is_root_mounted(added.path()),
            "the add mounted nothing"
        );

        let prefix = chan_library::registered_workspace_prefix(&stored).unwrap();
        let on = send(format!("/api/library/workspaces{prefix}/on"), String::new())
            .await
            .unwrap();
        assert_eq!(on.status(), StatusCode::OK, "the on was not answered");
        assert!(host.is_root_mounted(&stored), "the on mounted nothing");
        host.shutdown_all().await.unwrap();
    }

    // Unix-only for the same two reasons as
    // `add_answers_a_replaced_root_with_the_row_the_list_reports`.
    #[cfg(unix)]
    #[tokio::test]
    async fn on_answers_the_row_the_list_reports_healthy_and_replaced_alike() {
        let cfg = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let (host, router) = mutable_router(lib);

        let body = serde_json::json!({ "path": root.to_string_lossy() }).to_string();
        let (status, added) =
            request(&router, "POST", "/api/library/workspaces", Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let workspace_id = added["workspace_id"]
            .as_str()
            .expect("workspace id")
            .to_string();
        let on_uri = format!("/api/library/workspaces/{workspace_id}/on");

        // A healthy mount: the row, not a bare 204 a caller has to interpret.
        let (status, healthy) = request(&router, "POST", &on_uri, None).await;
        assert_eq!(status, StatusCode::OK, "on answered {status}: {healthy}");
        assert_eq!(healthy["status"], "running");
        assert_eq!(healthy["on"], true);
        assert_eq!(healthy["workspace_id"], workspace_id.as_str());
        assert!(
            healthy["error"].is_null(),
            "a healthy row carries no reason: {healthy}"
        );

        // The root is replaced under the live tenant: same path, new inode.
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir(&root).unwrap();

        let (status, degraded) = request(&router, "POST", &on_uri, None).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "on over a degraded mount answered {status}: {degraded}"
        );
        let (status, rows) = request(&router, "GET", "/api/library/workspaces", None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = rows
            .as_array()
            .expect("array of rows")
            .iter()
            .find(|row| row["workspace_id"] == workspace_id.as_str())
            .expect("the workspace is listed");
        assert_eq!(
            &degraded, listed,
            "on and the list route disagree about the same workspace"
        );

        assert_eq!(degraded["status"], "unavailable");
        assert_eq!(
            degraded["on"], true,
            "a mounted-but-degraded row keeps the toggle on the action that helps"
        );
        let reason = degraded["error"]
            .as_str()
            .expect("a degraded row carries a reason");
        let stored = degraded["path"].as_str().expect("the row names its root");
        assert!(
            reason.starts_with(&format!("workspace root does not exist: {stored};")),
            "the reason must name the root the row lists ({stored}): {reason}"
        );
        assert!(
            reason.contains("chan close"),
            "the reason must name a verb that clears the state: {reason}"
        );
        // Answering is not a teardown: the tenant and its live state stay up
        // for `off` or `chan close` to clear.
        assert!(host.is_root_mounted(&root), "on tore the tenant down");
    }

    /// A writer flock held elsewhere is not the degraded-root condition and does
    /// not become a row: `on` cannot mount at all and answers a conflict.
    #[cfg(unix)]
    #[tokio::test]
    async fn on_over_a_foreign_locked_workspace_answers_a_conflict_envelope() {
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).expect("register");
        let (host, router) = mutable_router(lib);
        let _foreign = hold_foreign_lock(host.library(), root.path());

        let workspace_id = allocate_workspace_prefix(root.path())
            .expect("prefix")
            .trim_start_matches('/')
            .to_string();
        let (status, body) = request(
            &router,
            "POST",
            &format!("/api/library/workspaces/{workspace_id}/on"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "locked on answered {status}");
        assert_eq!(
            body,
            serde_json::json!({
                "error": "This workspace is open in another chan process. Quit it and try again."
            })
        );
        assert!(
            !host.is_root_mounted(root.path()),
            "a refused on mounted the workspace anyway"
        );
    }

    #[tokio::test]
    async fn workspace_window_mint_requires_running_workspace() {
        let cfg = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(ws.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        host.install_window_registry(
            Arc::new(WindowRegistry::open(store.path().join("windows.json"))),
            "local".to_string(),
        );
        let app = launcher_router(host.clone(), None, None);
        let body = serde_json::json!({
            "kind": "workspace",
            "workspace_path": ws.path().to_string_lossy(),
            "start_terminal": true,
        })
        .to_string();

        let stopped = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/library/windows")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stopped.status(), StatusCode::CONFLICT);
        assert!(
            host.assemble_window_records().is_empty(),
            "rejected mints must not persist queued workspace windows"
        );

        let prefix = allocate_workspace_prefix(ws.path()).unwrap();
        host.open_or_get_registered_workspace(
            ws.path(),
            super::tenant_config("127.0.0.1:0".parse().unwrap(), &prefix),
        )
        .await
        .expect("mount workspace");

        let running = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/library/windows")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(running.status(), StatusCode::OK);
        assert_eq!(host.assemble_window_records().len(), 1);
        assert!(host.assemble_window_records()[0].start_terminal);

        let ordinary = serde_json::json!({
            "kind": "workspace",
            "workspace_path": ws.path().to_string_lossy(),
        })
        .to_string();
        let (status, _) = request(&app, "POST", "/api/library/windows", Some(&ordinary)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            host.assemble_window_records()
                .iter()
                .filter(|record| record.start_terminal)
                .count(),
            1
        );

        let (status, _) = request(
            &app,
            "POST",
            "/api/library/windows",
            Some(r#"{"kind":"terminal","start_terminal":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn tmux_routes_list_the_registry_records_and_refuse_an_unknown_connection() {
        let cfg = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        let registry = Arc::new(WindowRegistry::open(store.path().join("windows.json")));
        host.install_window_registry(Arc::clone(&registry), "local".to_string());
        let router = launcher_router(host.clone(), None, None);
        let (status, listed) = request(&router, "GET", "/api/library/tmux", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed,
            serde_json::json!([]),
            "no connection lists as an empty array"
        );
        // A record the host's hook put in the registry is what the route
        // lists, as the window feed's snapshot carries it.
        let record = chan_library::windows::TmuxConnectionRecord {
            connection: "term-7".into(),
            library_id: "local".into(),
            origin: chan_library::terminal_sessions::TmuxOrigin {
                program: "tmux".into(),
                command: Some("tmux -CC".into()),
                local: true,
            },
            version: "3.8".into(),
            session: None,
            windows: Vec::new(),
            window_cap: 8,
            errors: Vec::new(),
            control_window: "w-control".into(),
        };
        registry.set_tmux_connection(record.clone());
        let (status, listed) = request(&router, "GET", "/api/library/tmux", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed, serde_json::to_value(vec![record]).unwrap());
        assert_eq!(
            listed[0]["origin"],
            serde_json::json!({"program": "tmux", "command": "tmux -CC", "local": true})
        );
        assert!(
            listed[0].get("session").is_none(),
            "no session until announced"
        );
        // A request names a connection by its control session's id; a
        // record with no live control session behind it is unknown to the
        // request route, as a connection nobody has is.
        let (status, body) = request(
            &router,
            "POST",
            "/api/library/tmux/term-7/request",
            Some(r#"{"request":"new-window"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            serde_json::json!({"error": "tmux connection not found"})
        );
        let (status, _) = request(
            &router,
            "POST",
            "/api/library/tmux/term-7/request",
            Some(r#"{"request":"open-window"}"#),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "a request outside the closed set is refused before the lookup"
        );
    }

    #[tokio::test]
    async fn tmux_routes_list_fed_records_and_dispatch_actions_to_the_owning_library() {
        struct Feed(chan_library::windows::TmuxConnectionRecord);
        impl chan_library::DevserverFeedSource for Feed {
            fn windows(&self) -> Vec<crate::WindowRecord> {
                Vec::new()
            }
            fn tmux_connections(&self) -> Vec<chan_library::windows::TmuxConnectionRecord> {
                vec![self.0.clone()]
            }
            fn workspaces(&self) -> Vec<chan_library::LauncherWorkspace> {
                Vec::new()
            }
            fn pane_color(&self, _: &str) -> Option<String> {
                None
            }
        }
        let record = serde_json::from_value(serde_json::json!({
            "connection": "term-fed", "library_id": "lib-geekom",
            "origin": {"program": "tmux", "command": "tmux -CC", "local": true},
            "version": "3.5a", "session": {"id": "$0", "name": "work"},
            "windows": [], "window_cap": 8, "errors": [], "control_window": "w-control"
        }))
        .unwrap();
        let feed = Arc::new(Feed(record));
        let cfg = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            lib,
            crate::DesktopBridge {
                window_ops: Some(tx),
                window_titles: Default::default(),
            },
            crate::route_builder(),
        ));
        host.install_devserver_feed(feed.clone());
        let router = launcher_router(host, None, None);
        let (status, listed) = request(&router, "GET", "/api/library/tmux", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed, serde_json::json!([feed.0]));

        for body in [
            serde_json::json!({"request": "new-window"}),
            serde_json::json!({"request": "open-window", "window": "@9"}),
            serde_json::json!({"request": "detach"}),
            serde_json::json!({"request": "end"}),
        ] {
            let json = body.to_string();
            let action = request(
                &router,
                "POST",
                "/api/library/tmux/term-fed/request",
                Some(&json),
            );
            let reply = async {
                let crate::DesktopWindowOp::TmuxRequest {
                    library_id,
                    connection,
                    request,
                    reply,
                } = rx.recv().await.unwrap()
                else {
                    panic!("tmux action expected");
                };
                assert_eq!(library_id, "lib-geekom");
                assert_eq!(connection, "term-fed");
                assert_eq!(serde_json::to_value(request).unwrap(), body);
                reply.send(Ok(())).unwrap();
            };
            let ((status, _), ()) =
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    tokio::join!(action, reply)
                })
                .await
                .expect("fed action must dispatch and finish");
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        let (status, _) = request(
            &router,
            "POST",
            "/api/library/tmux/missing/request",
            Some(r#"{"request":"end"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(
            rx.try_recv().is_err(),
            "unknown ids must never reach a devserver"
        );
    }

    #[tokio::test]
    async fn workspace_window_label_route_persists_trimmed_text_and_clears_it() {
        let cfg = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let row = lib.register_workspace(workspace.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        host.install_window_registry(
            Arc::new(WindowRegistry::open(store.path().join("windows.json"))),
            "local".to_string(),
        );
        let prefix = allocate_workspace_prefix(workspace.path()).unwrap();
        host.open_or_get_registered_workspace(
            workspace.path(),
            super::tenant_config("127.0.0.1:0".parse().unwrap(), &prefix),
        )
        .await
        .expect("mount workspace");
        // The record stores the registry row's root, as the window route does;
        // the tempdir's own spelling is only an alias of it wherever the temp
        // path is not canonical.
        let record = host
            .mint_window(
                chan_library::windows::WindowKind::Workspace,
                Some(row.root_path.to_string_lossy().into_owned()),
            )
            .expect("mint workspace window");
        let router = launcher_router(host.clone(), None, None);
        let uri = format!("/api/library/windows/{}/label", record.window_id);

        let (status, _) = request(
            &router,
            "PUT",
            &uri,
            Some(r#"{"label":"  release checks  "}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, feed) = request(&router, "GET", "/api/library/windows", None).await;
        let listed = feed
            .as_array()
            .unwrap()
            .iter()
            .find(|window| window["window_id"] == record.window_id)
            .expect("window in feed");
        assert_eq!(listed["label"], "release checks");

        let (status, _) = request(&router, "PUT", &uri, Some(r#"{"label":"   "}"#)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, feed) = request(&router, "GET", "/api/library/windows", None).await;
        let listed = feed
            .as_array()
            .unwrap()
            .iter()
            .find(|window| window["window_id"] == record.window_id)
            .unwrap();
        assert!(listed.get("label").is_none(), "an empty label is omitted");

        let too_long = "x".repeat(chan_library::windows::MAX_WINDOW_LABEL_CHARS + 1);
        let body = serde_json::json!({ "label": too_long }).to_string();
        let (status, _) = request(&router, "PUT", &uri, Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn terminal_window_label_route_accepts_64_characters_and_rejects_65() {
        let cfg = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        let registry_path = store.path().join("windows.json");
        host.install_window_registry(
            Arc::new(WindowRegistry::open(registry_path.clone())),
            "local".to_string(),
        );
        let record = host
            .mint_window(chan_library::windows::WindowKind::Terminal, None)
            .expect("mint terminal window");
        let router = launcher_router(host, None, None);
        let uri = format!("/api/library/windows/{}/label", record.window_id);

        let exactly_max = "x".repeat(chan_library::windows::MAX_WINDOW_LABEL_CHARS);
        let body = serde_json::json!({ "label": exactly_max }).to_string();
        let (status, _) = request(&router, "PUT", &uri, Some(&body)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let persisted = WindowRegistry::open(registry_path)
            .snapshot()
            .into_iter()
            .find(|row| row.window_id == record.window_id)
            .expect("terminal persisted");
        assert_eq!(persisted.label, exactly_max);

        let too_long = "x".repeat(chan_library::windows::MAX_WINDOW_LABEL_CHARS + 1);
        let body = serde_json::json!({ "label": too_long }).to_string();
        let (status, _) = request(&router, "PUT", &uri, Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn list_without_registry_is_empty() {
        // The headless devserver/gateway installs no registry: GET returns `[]`
        // (200) on every surface -- no `serve_addr` gate.
        for mutable in [false, true] {
            let router = router_with(None, mutable);
            let (status, body) = request(&router, "GET", "/api/library/devservers", None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, serde_json::json!([]));
        }
    }

    #[tokio::test]
    async fn list_returns_seeded_rows_without_token() {
        let reg = Arc::new(FakeRegistry::seeded());
        let router = router_with(Some(reg), false);
        let (status, body) = request(&router, "GET", "/api/library/devservers", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[0]["id"], "ds1");
        assert_eq!(body[0]["host"], "box.example.com");
        assert_eq!(body[0]["port"], 8787);
        assert_eq!(body[0]["has_token"], true);
        // The token value is never serialized back, only its presence.
        assert!(body[0].get("token").is_none());
    }

    #[tokio::test]
    async fn add_on_loopback_returns_row_token_elided() {
        let reg = Arc::new(FakeRegistry::default());
        let router = router_with(Some(reg), true);
        let (status, body) = request(
            &router,
            "POST",
            "/api/library/devservers",
            Some(r#"{"host":"box","port":9000,"token":"secret"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["host"], "box");
        assert_eq!(body["port"], 9000);
        assert_eq!(body["has_token"], true);
        assert!(body.get("token").is_none(), "token must not echo back");
    }

    #[tokio::test]
    async fn add_rejected_by_registry_is_400() {
        let reg = Arc::new(FakeRegistry::default());
        let router = router_with(Some(reg), true);
        let (status, _) = request(
            &router,
            "POST",
            "/api/library/devservers",
            Some(r#"{"host":"bad","port":1}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn mutation_on_read_only_surface_is_403() {
        // require_mutable runs FIRST: even with a registry installed, the
        // read-only surface refuses every mutation with 403.
        let reg = Arc::new(FakeRegistry::seeded());
        let router = router_with(Some(reg), false);
        for (method, uri, body) in [
            (
                "POST",
                "/api/library/devservers",
                Some(r#"{"host":"x","port":1}"#),
            ),
            (
                "PUT",
                "/api/library/devservers/ds1",
                Some(r#"{"host":"x","port":1}"#),
            ),
            ("DELETE", "/api/library/devservers/ds1", None),
        ] {
            let (status, _) = request(&router, method, uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn mutation_without_registry_is_404() {
        // Loopback (mutable) but no registry installed -- defensive 404 (the
        // desktop loopback always installs one).
        let router = router_with(None, true);
        let (status, _) = request(
            &router,
            "POST",
            "/api/library/devservers",
            Some(r#"{"host":"x","port":1}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn update_and_remove_missing_id_is_404() {
        let reg = Arc::new(FakeRegistry::default());
        let router = router_with(Some(reg), true);
        // A synthesized gateway row id rides the same missing-id path: it is
        // never in the persisted registry, so mutations on it answer 404.
        let synth = format!("gw:1a2b3c4d:alice:{}", "a".repeat(64));
        for id in ["nope", synth.as_str()] {
            let (put_status, _) = request(
                &router,
                "PUT",
                &format!("/api/library/devservers/{id}"),
                Some(r#"{"host":"x","port":1}"#),
            )
            .await;
            assert_eq!(put_status, StatusCode::NOT_FOUND, "PUT {id}");
            let (del_status, _) = request(
                &router,
                "DELETE",
                &format!("/api/library/devservers/{id}"),
                None,
            )
            .await;
            assert_eq!(del_status, StatusCode::NOT_FOUND, "DELETE {id}");
        }
    }

    /// A grant is all-or-nothing: a grantee adds, edits and removes devserver
    /// registry rows exactly as the owner and a local caller do.
    #[tokio::test]
    async fn phone_launcher_keeps_devserver_registry_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open_at(dir.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(library, crate::phone_route_builder()));
        host.install_devserver_registry(Arc::new(FakeRegistry::seeded()));
        let cell = Arc::new(OnceLock::new());
        cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap())
            .unwrap();
        let router = super::installed_phone_launcher_router(
            &host,
            None,
            Arc::clone(&cell),
            Arc::new([7u8; 32]),
            Arc::new(std::sync::RwLock::new(cell.get().copied())),
        );
        let (status, body) = request(
            &router,
            "POST",
            "/api/library/devservers",
            Some(r#"{"host":"other","port":9000}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = request(
            &router,
            "PUT",
            "/api/library/devservers/ds1",
            Some(r#"{"host":"box.example.com","port":8788}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = request(&router, "DELETE", "/api/library/devservers/ds1", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    #[tokio::test]
    async fn a_grantee_manages_the_devserver_registry_like_the_owner() {
        for caller in Caller::ALL {
            let router = router_with(Some(Arc::new(FakeRegistry::seeded())), true);
            let (status, body) = request_as(
                &router,
                caller,
                "POST",
                "/api/library/devservers",
                Some(r#"{"host":"other","port":9000}"#),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{caller:?} add");
            assert_eq!(body["host"], "other", "{caller:?} add");
            let (status, body) = request_as(
                &router,
                caller,
                "PUT",
                "/api/library/devservers/ds1",
                Some(r#"{"host":"box.example.com","port":8788}"#),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{caller:?} update");
            assert_eq!(body["port"], 8788, "{caller:?} update");
            let (status, _) = request_as(
                &router,
                caller,
                "DELETE",
                "/api/library/devservers/ds1",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{caller:?} remove");
        }
    }

    #[tokio::test]
    async fn remove_existing_is_204() {
        let reg = Arc::new(FakeRegistry::seeded());
        let router = router_with(Some(reg), true);
        let (status, _) = request(&router, "DELETE", "/api/library/devservers/ds1", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn add_devserver_carries_no_color_but_round_trips_auto_hide_control() {
        // The add/edit form carries no `color` (that is set from the
        // focus-border flow), but it DOES carry `auto_hide_control`,
        // echoed back.
        let reg = Arc::new(FakeRegistry::default());
        let router = router_with(Some(reg), true);
        let (status, body) = request(
            &router,
            "POST",
            "/api/library/devservers",
            Some(r#"{"host":"box","port":9000,"auto_hide_control":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["color"], serde_json::Value::Null);
        assert_eq!(body["auto_hide_control"], true);
    }

    /// An in-memory [`LocalColorStore`] so the local-color routes are exercised
    /// without a desktop: `get` reads the current value, `set` overwrites it.
    #[derive(Default)]
    struct FakeColorStore {
        color: Mutex<Option<String>>,
    }

    impl LocalColorStore for FakeColorStore {
        fn get(&self) -> Option<String> {
            self.color.lock().unwrap().clone()
        }
        fn set(&self, color: Option<String>) -> Result<(), String> {
            *self.color.lock().unwrap() = color;
            Ok(())
        }
    }

    /// A launcher router with an optional local-color store installed (the colour
    /// routes need no devserver registry). `mutable` opens the PUT gate.
    fn color_router(store: Option<Arc<dyn LocalColorStore>>, mutable: bool) -> axum::Router {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open_at(dir.path().join("config.toml")).unwrap();
        std::mem::forget(dir);
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        if let Some(store) = store {
            host.install_local_color_store(store);
        }
        let serve_addr = mutable.then(|| {
            let cell = OnceLock::new();
            let _ = cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap());
            Arc::new(cell)
        });
        launcher_router(host, None, serve_addr)
    }

    #[tokio::test]
    async fn local_color_get_default_is_null_without_store() {
        // No store installed (headless): GET reports the default accent as null.
        let router = color_router(None, true);
        let (status, body) = request(&router, "GET", "/api/library/local-color", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["color"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn local_color_set_then_get_round_trips() {
        let store = Arc::new(FakeColorStore::default());
        let router = color_router(Some(store), true);
        let (set_status, _) = request(
            &router,
            "PUT",
            "/api/library/local-color",
            Some(r##"{"color":"#0af"}"##),
        )
        .await;
        assert_eq!(set_status, StatusCode::NO_CONTENT);
        let (get_status, body) = request(&router, "GET", "/api/library/local-color", None).await;
        assert_eq!(get_status, StatusCode::OK);
        assert_eq!(body["color"], "#0af");
    }

    #[tokio::test]
    async fn local_color_set_works_on_the_devserver_surface_not_loopback_only() {
        // A library's colour is settable on its OWN serving host, including the
        // read-only/devserver surface (`mutable=false`): no `require_mutable`, so
        // a devserver window can set its devserver's colour. 204 with a store.
        let devserver_surface = color_router(Some(Arc::new(FakeColorStore::default())), false);
        let (status, _) = request(
            &devserver_surface,
            "PUT",
            "/api/library/local-color",
            Some(r##"{"color":"#0af"}"##),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // No store installed: 404 (defensive) on any surface.
        let no_store = color_router(None, false);
        let (status, _) = request(
            &no_store,
            "PUT",
            "/api/library/local-color",
            Some(r##"{"color":"#0af"}"##),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// An in-memory [`LocalThemeStore`] so the local-theme routes are exercised
    /// without a desktop.
    #[derive(Default)]
    struct FakeThemeStore {
        theme: Mutex<Option<String>>,
    }

    impl LocalThemeStore for FakeThemeStore {
        fn get(&self) -> Option<String> {
            self.theme.lock().unwrap().clone()
        }
        fn set(&self, theme: Option<String>) -> Result<(), String> {
            *self.theme.lock().unwrap() = theme;
            Ok(())
        }
    }

    /// A launcher router with an optional local-theme store installed.
    fn theme_router(store: Option<Arc<dyn LocalThemeStore>>) -> axum::Router {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open_at(dir.path().join("config.toml")).unwrap();
        std::mem::forget(dir);
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        if let Some(store) = store {
            host.install_local_theme_store(store);
        }
        launcher_router(host, None, None)
    }

    #[tokio::test]
    async fn local_theme_get_default_is_null_without_store() {
        // No store installed (headless devserver): GET reports OS-follow as null.
        let router = theme_router(None);
        let (status, body) = request(&router, "GET", "/api/library/local-theme", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["theme"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn local_theme_set_then_get_round_trips() {
        let store = Arc::new(FakeThemeStore::default());
        let router = theme_router(Some(store));
        let (set_status, _) = request(
            &router,
            "PUT",
            "/api/library/local-theme",
            Some(r#"{"theme":"light"}"#),
        )
        .await;
        assert_eq!(set_status, StatusCode::NO_CONTENT);
        let (get_status, body) = request(&router, "GET", "/api/library/local-theme", None).await;
        assert_eq!(get_status, StatusCode::OK);
        assert_eq!(body["theme"], "light");
    }

    #[tokio::test]
    async fn local_theme_set_404s_without_store_never_403() {
        // The config sub-router carries no `require_mutable`, so a store-less
        // surface answers 404 (not 403). The launcher PUT is best-effort and
        // swallows this rather than keying on a status code.
        let router = theme_router(None);
        let (status, _) = request(
            &router,
            "PUT",
            "/api/library/local-theme",
            Some(r#"{"theme":"light"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The library's pane colour and theme are settings a grantee changes as the
    /// owner does.
    #[tokio::test]
    async fn a_grantee_sets_the_library_appearance_like_the_owner() {
        for caller in Caller::ALL {
            let color = color_router(Some(Arc::new(FakeColorStore::default())), true);
            let (status, _) = request_as(
                &color,
                caller,
                "PUT",
                "/api/library/local-color",
                Some(r##"{"color":"#0af"}"##),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{caller:?} colour");
            let (_, body) =
                request_as(&color, caller, "GET", "/api/library/local-color", None).await;
            assert_eq!(body["color"], "#0af", "{caller:?} colour");

            let theme = theme_router(Some(Arc::new(FakeThemeStore::default())));
            let (status, _) = request_as(
                &theme,
                caller,
                "PUT",
                "/api/library/local-theme",
                Some(r#"{"theme":"light"}"#),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{caller:?} theme");
        }
    }

    /// The forced removal ends the live terminal and the workspace in one
    /// call. Its teardown is given a release budget past any host's cost, so
    /// the 204 reads that the removal let the workspace go and never how fast
    /// the host ran the teardown; a removal that never lets it go answers
    /// still releasing at that budget instead. The outer bound only turns a
    /// hang into a red.
    ///
    /// The runtime is built here rather than by `tokio::test` so the test
    /// ends with that red: after a removal that never lets the workspace go,
    /// the teardown keeps a blocking thread looking for the release, and a
    /// runtime's drop waits for its blocking threads without a bound.
    #[test]
    fn local_workspace_remove_confirms_on_live_terminals_then_force_removes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let removed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(forced_removal_after_a_live_terminal_confirmation())
        }));
        runtime.shutdown_background();
        if let Err(panic) = removed {
            std::panic::resume_unwind(panic);
        }
    }

    async fn forced_removal_after_a_live_terminal_confirmation() {
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        host.test_set_shutdown_release_budget(HANG_GUARD / 2);
        let prefix = chan_library::allocate_workspace_prefix(root.path()).unwrap();
        tokio::time::timeout(HANG_GUARD, async {
            host.open_registered_workspace(
                root.path(),
                chan_library::ServeConfig {
                    addr: "127.0.0.1:0".parse().unwrap(),
                    no_token: true,
                    prefix: prefix.clone(),
                    idle_timeout: None,
                    open_browser: false,
                    search_aggression: None,
                    settings_disabled: false,
                    verbose: false,
                },
            )
            .await
            .expect("mount workspace");
            let command = if cfg!(windows) {
                "ping -n 60 127.0.0.1"
            } else {
                "sleep 60"
            };
            let create = Request::builder()
                .method("POST")
                .uri(format!("{prefix}/api/terminals"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({"name": "t", "command": command}).to_string(),
                ))
                .unwrap();
            let created = host.clone().router().oneshot(create).await.unwrap();
            assert_eq!(created.status(), StatusCode::CREATED, "terminal spawned");
            assert_eq!(host.tenant_terminal_session_count(&prefix), 1);

            let serve_addr = OnceLock::new();
            serve_addr
                .set("127.0.0.1:8080".parse::<SocketAddr>().unwrap())
                .unwrap();
            let launcher = launcher_router(host.clone(), None, Some(Arc::new(serve_addr)));
            let uri = format!("/api/library/workspaces{prefix}");
            let (status, body) = request(&launcher, "DELETE", &uri, None).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(
                body,
                serde_json::json!({
                    "error": "workspace has 1 live terminal session(s); close them or force",
                    "code": "live_terminals",
                    "active_terminals": 1,
                })
            );
            assert_eq!(host.tenant_terminal_session_count(&prefix), 1);

            let (status, _) =
                request(&launcher, "DELETE", &format!("{uri}?force=true"), None).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "forced remove");
            assert_eq!(host.tenant_terminal_session_count(&prefix), 0);
            let (status, _) = request(&launcher, "DELETE", &uri, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "workspace was unregistered");
        })
        .await
        .expect("workspace removal must finish");
    }

    #[tokio::test]
    async fn local_workspace_off_confirms_on_live_terminals_then_force_offs() {
        // Parity with the devserver off: an unforced local off of a workspace
        // with live terminals → 409 `live_terminals` (the shared shape the
        // launcher already parses); retry with force:true → 204.
        let cfg = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        std::mem::forget(cfg);
        lib.register_workspace(root.path()).unwrap();
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));

        let prefix = chan_library::allocate_workspace_prefix(root.path()).unwrap();
        let id = prefix.trim_start_matches('/').to_string();
        host.open_registered_workspace(
            root.path(),
            chan_library::ServeConfig {
                addr: "127.0.0.1:0".parse().unwrap(),
                no_token: true,
                prefix: prefix.clone(),
                idle_timeout: None,
                open_browser: false,
                search_aggression: None,
                settings_disabled: false,
                verbose: false,
            },
        )
        .await
        .expect("mount workspace");

        // Spawn a live terminal in the workspace tenant via its HTTP create
        // endpoint (no-token tenant → no auth needed).
        let create = Request::builder()
            .method("POST")
            .uri(format!("{prefix}/api/terminals"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"name":"t","command":"sleep 60"}"#))
            .unwrap();
        let created = host.clone().router().oneshot(create).await.unwrap();
        assert_eq!(created.status(), StatusCode::CREATED, "terminal spawned");
        assert_eq!(host.tenant_terminal_session_count(&prefix), 1);

        let serve_addr = {
            let cell = OnceLock::new();
            let _ = cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap());
            Arc::new(cell)
        };
        let launcher = launcher_router(host.clone(), None, Some(serve_addr));
        let off_uri = format!("/api/library/workspaces/{id}/off");
        let remove_uri = format!("/api/library/workspaces/{id}");

        // Unforced off → 409 + the shared live_terminals body with the count.
        let (status, body) = request(&launcher, "POST", &off_uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            serde_json::json!({
                "error": "workspace has 1 live terminal session(s); close them or force",
                "code": "live_terminals",
                "active_terminals": 1,
            })
        );
        assert_eq!(host.tenant_terminal_session_count(&prefix), 1);

        // Unforced remove uses the same owner-side guard and body, and leaves
        // the running workspace intact.
        let (status, body) = request(&launcher, "DELETE", &remove_uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            serde_json::json!({
                "error": "workspace has 1 live terminal session(s); close them or force",
                "code": "live_terminals",
                "active_terminals": 1,
            })
        );
        assert_eq!(host.tenant_terminal_session_count(&prefix), 1);

        // Retry with force → the off goes through (204).
        let (status, _) = request(&launcher, "POST", &off_uri, Some(r#"{"force":true}"#)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}

#[cfg(test)]
mod gateway_route_tests {
    //! The gateway CRUD guard stack, mirroring the devserver trio:
    //! `require_mutable` first (403 read-only) then registry-keyed (404
    //! absent / 400 rejected). Connect/disconnect are bridge ops covered in
    //! `window_op_route_tests`.
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex, OnceLock};

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use chan_workspace::Library;
    use tower::ServiceExt;

    use super::launcher_router;
    use crate::route_authority::test_support::Caller;
    use crate::{GatewayEntry, GatewayInput, GatewayRegistry, GatewayStatus, WorkspaceHost};

    /// An in-memory `GatewayRegistry` standing in for the desktop config so
    /// the route gates are exercised without a desktop. `add` echoes the
    /// input back as a stored row; `add`/`update` reject the sentinel url
    /// `"bad"` to drive the 400 path; `update`/`remove` answer
    /// `Ok(None)`/`Ok(false)` unless the id is present.
    #[derive(Default)]
    struct FakeGatewayRegistry {
        rows: Mutex<Vec<GatewayEntry>>,
    }

    impl FakeGatewayRegistry {
        fn seeded() -> Self {
            FakeGatewayRegistry {
                rows: Mutex::new(vec![GatewayEntry {
                    id: "gw-1a2b3c4d".into(),
                    url: "https://gw.chan.app".into(),
                    label: "work".into(),
                    enabled: true,
                    status: GatewayStatus::Disconnected,
                    pending_signin: false,
                    devserver_count: 0,
                    last_error: None,
                    wireguard: None,
                    wireguard_status: None,
                    wireguard_ingresses: Vec::new(),
                    wireguard_public_key: None,
                    wireguard_enrolled: false,
                }]),
            }
        }
    }

    impl GatewayRegistry for FakeGatewayRegistry {
        fn list(&self) -> Vec<GatewayEntry> {
            self.rows.lock().unwrap().clone()
        }
        fn add(&self, input: GatewayInput) -> Result<GatewayEntry, String> {
            if input.url == "bad" {
                return Err("rejected url".into());
            }
            let entry = GatewayEntry {
                id: "gw-feedface".into(),
                url: input.url,
                label: input.label.unwrap_or_default(),
                enabled: true,
                status: GatewayStatus::Disconnected,
                pending_signin: false,
                devserver_count: 0,
                last_error: None,
                wireguard: None,
                wireguard_status: None,
                wireguard_ingresses: Vec::new(),
                wireguard_public_key: None,
                wireguard_enrolled: false,
            };
            self.rows.lock().unwrap().push(entry.clone());
            Ok(entry)
        }
        fn update(&self, id: &str, input: GatewayInput) -> Result<Option<GatewayEntry>, String> {
            if input.url == "bad" {
                return Err("rejected url".into());
            }
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows.iter_mut().find(|r| r.id == id) else {
                return Ok(None);
            };
            row.label = input.label.unwrap_or_default();
            Ok(Some(row.clone()))
        }
        fn remove(&self, id: &str) -> Result<bool, String> {
            let mut rows = self.rows.lock().unwrap();
            let before = rows.len();
            rows.retain(|r| r.id != id);
            Ok(rows.len() != before)
        }
    }

    /// A launcher router over an empty host with the given gateway registry
    /// installed (or none). `mutable` true → a loopback surface with a bound
    /// `serve_addr`; false → the read-only surface.
    fn router_with(registry: Option<Arc<dyn GatewayRegistry>>, mutable: bool) -> axum::Router {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open_at(dir.path().join("config.toml")).unwrap();
        // The router never reads the config file again; leak the dir so the
        // path the Library holds stays valid for the (short) test body.
        std::mem::forget(dir);
        let host = Arc::new(WorkspaceHost::new(lib, crate::route_builder()));
        if let Some(reg) = registry {
            host.install_gateway_registry(reg);
        }
        let serve_addr = mutable.then(|| {
            let cell = OnceLock::new();
            let _ = cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap());
            Arc::new(cell)
        });
        launcher_router(host, None, serve_addr)
    }

    async fn request(
        router: &axum::Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        request_as(router, Caller::Local, method, uri, body).await
    }

    /// [`request`] as `caller`. These routers carry no bearer, so a local
    /// caller presents nothing.
    async fn request_as(
        router: &axum::Router,
        caller: Caller,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = caller.stamp(Request::builder().method(method).uri(uri), None);
        let body = if let Some(b) = body {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        } else {
            Body::empty()
        };
        let response = router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    /// A grant is all-or-nothing: a grantee adds, renames and removes gateway
    /// registry rows exactly as the owner and a local caller do.
    #[tokio::test]
    async fn phone_launcher_keeps_gateway_registry_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open_at(dir.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(library, crate::phone_route_builder()));
        host.install_gateway_registry(Arc::new(FakeGatewayRegistry::seeded()));
        let cell = Arc::new(OnceLock::new());
        cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap())
            .unwrap();
        let router = super::installed_phone_launcher_router(
            &host,
            None,
            Arc::clone(&cell),
            Arc::new([7u8; 32]),
            Arc::new(std::sync::RwLock::new(cell.get().copied())),
        );
        let (status, body) = request(
            &router,
            "POST",
            "/api/library/gateways",
            Some(r#"{"url":"https://other.chan.app"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = request(
            &router,
            "PUT",
            "/api/library/gateways/gw-1a2b3c4d",
            Some(r#"{"url":"https://gw.chan.app","label":"prod"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) =
            request(&router, "DELETE", "/api/library/gateways/gw-1a2b3c4d", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    #[tokio::test]
    async fn a_grantee_manages_the_gateway_registry_like_the_owner() {
        for caller in Caller::ALL {
            let router = router_with(Some(Arc::new(FakeGatewayRegistry::seeded())), true);
            let (status, body) = request_as(
                &router,
                caller,
                "POST",
                "/api/library/gateways",
                Some(r#"{"url":"https://other.chan.app"}"#),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{caller:?} add");
            assert_eq!(body["id"], "gw-feedface", "{caller:?} add");
            let (status, body) = request_as(
                &router,
                caller,
                "PUT",
                "/api/library/gateways/gw-1a2b3c4d",
                Some(r#"{"url":"https://gw.chan.app","label":"prod"}"#),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{caller:?} rename");
            assert_eq!(body["label"], "prod", "{caller:?} rename");
            let (status, _) = request_as(
                &router,
                caller,
                "DELETE",
                "/api/library/gateways/gw-1a2b3c4d",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{caller:?} remove");
        }
    }

    #[tokio::test]
    async fn list_serves_empty_without_registry_on_both_surfaces() {
        for mutable in [true, false] {
            let router = router_with(None, mutable);
            let (status, body) = request(&router, "GET", "/api/library/gateways", None).await;
            assert_eq!(status, StatusCode::OK, "mutable={mutable}");
            assert_eq!(body, serde_json::json!([]), "mutable={mutable}");
        }
    }

    #[tokio::test]
    async fn list_returns_seeded_rows() {
        let router = router_with(Some(Arc::new(FakeGatewayRegistry::seeded())), false);
        let (status, body) = request(&router, "GET", "/api/library/gateways", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[0]["id"], "gw-1a2b3c4d");
        assert_eq!(body[0]["url"], "https://gw.chan.app");
        assert_eq!(body[0]["status"], "disconnected");
        assert_eq!(body[0]["devserver_count"], 0);
        assert_eq!(body[0]["last_error"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn add_on_loopback_returns_row_and_label_is_optional() {
        let router = router_with(Some(Arc::new(FakeGatewayRegistry::default())), true);
        let (status, body) = request(
            &router,
            "POST",
            "/api/library/gateways",
            Some(r#"{"url":"https://gw.chan.app"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "gw-feedface");
        assert_eq!(body["label"], "");
        assert_eq!(body["enabled"], true);
    }

    #[tokio::test]
    async fn add_rejected_by_registry_is_400() {
        let router = router_with(Some(Arc::new(FakeGatewayRegistry::default())), true);
        let (status, _) = request(
            &router,
            "POST",
            "/api/library/gateways",
            Some(r#"{"url":"bad"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn update_renames_and_missing_id_is_404() {
        let router = router_with(Some(Arc::new(FakeGatewayRegistry::seeded())), true);
        let (status, body) = request(
            &router,
            "PUT",
            "/api/library/gateways/gw-1a2b3c4d",
            Some(r#"{"url":"https://gw.chan.app","label":"prod"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "gw-1a2b3c4d");
        assert_eq!(body["label"], "prod");
        let (status, _) = request(
            &router,
            "PUT",
            "/api/library/gateways/gw-ghost",
            Some(r#"{"url":"https://gw.chan.app","label":"prod"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn update_rejected_by_registry_is_400() {
        let router = router_with(Some(Arc::new(FakeGatewayRegistry::seeded())), true);
        let (status, _) = request(
            &router,
            "PUT",
            "/api/library/gateways/gw-1a2b3c4d",
            Some(r#"{"url":"bad"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn mutation_on_read_only_surface_is_403() {
        // require_mutable runs FIRST: even with a registry installed, the
        // read-only surface refuses every mutation.
        let router = router_with(Some(Arc::new(FakeGatewayRegistry::seeded())), false);
        for (method, uri, body) in [
            (
                "POST",
                "/api/library/gateways",
                Some(r#"{"url":"https://x.example"}"#),
            ),
            (
                "PUT",
                "/api/library/gateways/gw-1a2b3c4d",
                Some(r#"{"url":"https://gw.chan.app","label":"x"}"#),
            ),
            ("DELETE", "/api/library/gateways/gw-1a2b3c4d", None),
        ] {
            let (status, _) = request(&router, method, uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn mutation_without_registry_is_404() {
        // Loopback (mutable) but no registry installed -- defensive 404 (the
        // desktop loopback always installs one).
        let router = router_with(None, true);
        let (status, _) = request(
            &router,
            "POST",
            "/api/library/gateways",
            Some(r#"{"url":"https://x.example"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = request(
            &router,
            "PUT",
            "/api/library/gateways/gw-x",
            Some(r#"{"url":"https://x.example"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = request(&router, "DELETE", "/api/library/gateways/gw-x", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn remove_existing_is_204_and_missing_is_404() {
        let router = router_with(Some(Arc::new(FakeGatewayRegistry::seeded())), true);
        let (status, _) =
            request(&router, "DELETE", "/api/library/gateways/gw-1a2b3c4d", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) =
            request(&router, "DELETE", "/api/library/gateways/gw-1a2b3c4d", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[cfg(test)]
mod window_op_route_tests {
    //! The launcher window open/hide routes: with a desktop bridge attached they
    //! dispatch and answer 204; with none (the standalone serve / devserver
    //! surface) they answer 409 carrying `NO_DESKTOP`.
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use chan_library::windows::WindowRegistry;
    use chan_workspace::Library;
    use tower::ServiceExt;

    use super::{launcher_router, leader_gate};
    use crate::route_authority::test_support::Caller;
    use crate::{
        DesktopBridge, DesktopWindowOp, DevserverFeedSource, LauncherWorkspace,
        SetWorkspaceOnOutcome, WindowKind, WindowOrigin, WindowRecord, WireguardKeyOutcome,
        WorkspaceHost, WorkspaceStatus, NO_DESKTOP,
    };

    struct RemoteWindowFeed(WindowRecord);

    impl DevserverFeedSource for RemoteWindowFeed {
        fn tmux_connections(&self) -> Vec<chan_library::windows::TmuxConnectionRecord> {
            Vec::new()
        }
        fn windows(&self) -> Vec<WindowRecord> {
            vec![self.0.clone()]
        }

        fn workspaces(&self) -> Vec<LauncherWorkspace> {
            Vec::new()
        }

        fn pane_color(&self, _library_id: &str) -> Option<String> {
            None
        }
    }

    fn library() -> Library {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open_at(dir.path().join("config.toml")).unwrap();
        // The router never reads the config file again; leak the dir so the path
        // the Library holds stays valid for the (short) test body.
        std::mem::forget(dir);
        lib
    }

    async fn post(router: &axum::Router, uri: &str) -> (StatusCode, String) {
        send(router, "POST", uri, None).await
    }

    /// One connected devserver's workspace row as the desktop tags it before
    /// handing it back over the bridge: keyed by its remote mount slug and
    /// discriminated by `devserver_id`. `error` carries the reason a mounted
    /// workspace is `unavailable` rather than `running`.
    fn devserver_row(prefix: &str, on: bool, error: Option<&str>) -> LauncherWorkspace {
        LauncherWorkspace {
            workspace_id: prefix.to_string(),
            path: format!("/remote/{prefix}"),
            label: prefix.to_string(),
            on,
            library_id: Some("lib-abc".to_string()),
            devserver_id: Some("ds1".to_string()),
            prefix: prefix.to_string(),
            status: match error {
                Some(_) => WorkspaceStatus::Unavailable,
                None => WorkspaceStatus::Running,
            },
            error: error.map(str::to_string),
        }
    }

    /// Drive any method, optionally with a JSON body (sets the content-type so the
    /// `Json` extractor accepts it -- needed for `workspaces/open`).
    async fn send(
        router: &axum::Router,
        method: &str,
        uri: &str,
        json: Option<&str>,
    ) -> (StatusCode, String) {
        send_as(router, Caller::Local, method, uri, json).await
    }

    /// [`send`] as `caller`. A local caller presents no bearer: these tests
    /// build public routers or drive the always-public launcher shell.
    async fn send_as(
        router: &axum::Router,
        caller: Caller,
        method: &str,
        uri: &str,
        json: Option<&str>,
    ) -> (StatusCode, String) {
        let mut builder = caller.stamp(Request::builder().method(method).uri(uri), None);
        let body = match json {
            Some(j) => {
                builder = builder.header("content-type", "application/json");
                Body::from(j.to_string())
            }
            None => Body::empty(),
        };
        let response = router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn leader_gate_is_honest_client_policy() {
        // Leaderless: allowed regardless of any claim.
        assert!(leader_gate(None, None).is_ok());
        assert!(leader_gate(None, Some("w-x")).is_ok());
        // A live leader: a matching claim passes.
        assert!(leader_gate(Some("w-leader".into()), Some("w-leader")).is_ok());
        // A live leader: a legacy caller with NO claim passes (the desktop path).
        assert!(leader_gate(Some("w-leader".into()), None).is_ok());
        // A live leader plus a PRESENT, mismatching claim is the only rejection.
        let err = leader_gate(Some("w-leader".into()), Some("w-other")).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn mint_is_allowed_when_leaderless_and_for_legacy_callers() {
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let store = tempfile::tempdir().unwrap();
        host.install_window_registry(
            Arc::new(chan_library::windows::WindowRegistry::open(
                store.path().join("windows.json"),
            )),
            "local".into(),
        );
        std::mem::forget(store);
        let router = launcher_router(host, None, None);

        // No tenant is mounted, so the target terminal tenant has no live leader:
        // a mint is allowed even with a claimed acting id (leaderless establishes
        // leadership later at the /ws connect).
        let (status, _) = send(
            &router,
            "POST",
            "/api/library/windows",
            Some(r#"{"kind":"terminal","acting_window_id":"w-claims-lead"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "leaderless mint with a claim");

        // A legacy caller with no acting id is allowed too.
        let (status, _) = send(
            &router,
            "POST",
            "/api/library/windows",
            Some(r#"{"kind":"terminal"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "legacy mint");
    }

    #[tokio::test]
    async fn open_and_hide_with_a_desktop_are_204() {
        // A fake desktop drains the op channel and replies Ok(()) to the unit-reply
        // ops, so the route maps the dispatch success to 204.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DesktopWindowOp>(4);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library(),
            bridge,
            crate::route_builder(),
        ));
        tokio::spawn(async move {
            while let Some(op) = rx.recv().await {
                match op {
                    DesktopWindowOp::Open { reply, .. }
                    | DesktopWindowOp::Hide { reply, .. }
                    | DesktopWindowOp::ConnectDevserver { reply, .. }
                    | DesktopWindowOp::DisconnectDevserver { reply, .. }
                    | DesktopWindowOp::GrantDevserverNativeTrust { reply, .. }
                    | DesktopWindowOp::RevokeDevserverNativeTrust { reply, .. }
                    | DesktopWindowOp::OpenDevserverTerminal { reply, .. }
                    | DesktopWindowOp::OpenDevserverWorkspace { reply, .. }
                    | DesktopWindowOp::ConnectGateway { reply, .. }
                    | DesktopWindowOp::DisconnectGateway { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                    DesktopWindowOp::SetDevserverWorkspaceOn { reply, .. }
                    | DesktopWindowOp::ForgetDevserverWorkspace { reply, .. } => {
                        let _ = reply.send(Ok(SetWorkspaceOnOutcome::Done { workspace: None }));
                    }
                    DesktopWindowOp::PickFolder { reply } => {
                        let _ = reply.send(Ok(Some("/picked/dir".to_string())));
                    }
                    _ => {}
                }
            }
        });
        let router = launcher_router(host, None, None);
        for verb in ["open", "hide"] {
            let (status, _) = post(&router, &format!("/api/library/windows/w-1/{verb}")).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{verb}");
        }
        // Devserver connect rides the same bridge: a desktop drains it and the
        // route maps the dispatch success to 204.
        let (status, _) = post(&router, "/api/library/devservers/ds1/connect").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "connect");
        for method in ["PUT", "DELETE"] {
            let (status, _) = send(
                &router,
                method,
                "/api/library/devservers/gw%3A1%3Aalice%3Adev/native-trust",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "native trust {method}");
        }
        // The 5 new devserver bridge ops ride the same bridge → 204. disconnect +
        // terminal take no body; open carries {path}; on/off/forget carry {prefix}.
        for uri in [
            "/api/library/devservers/ds1/disconnect",
            "/api/library/devservers/ds1/terminal",
        ] {
            let (status, _) = post(&router, uri).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        }
        // Gateway connect/disconnect ride the same bridge → 204.
        for uri in [
            "/api/library/gateways/gw-1/connect",
            "/api/library/gateways/gw-1/disconnect",
        ] {
            let (status, _) = post(&router, uri).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        }
        let (status, _) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/open",
            Some(r#"{"path":"/remote/ws"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "workspaces/open");
        for uri in [
            "/api/library/devservers/ds1/workspaces/off",
            "/api/library/devservers/ds1/workspaces/forget",
        ] {
            let (status, _) = send(&router, "POST", uri, Some(r#"{"prefix":"myws"}"#)).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        }
        // Turn-on answers the row the desktop carried back, and 204 when it
        // carried none -- this desktop replies without one.
        let (status, body) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/on",
            Some(r#"{"prefix":"myws"}"#),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "workspaces/on without a row"
        );
        assert!(body.is_empty(), "a row-less on answers no body");
        // Pick-folder returns the chosen path as a JSON string (200).
        let (status, body) = post(&router, "/api/library/fs/pick-folder").await;
        assert_eq!(status, StatusCode::OK, "pick-folder");
        assert_eq!(body, "\"/picked/dir\"", "pick-folder path json");
    }

    #[tokio::test]
    async fn gateway_wireguard_key_answers_each_desktop_outcome() {
        // A fake desktop answers the key op by id: a generated row, a gateway
        // that enrolls no peers, an unknown id and a failure.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DesktopWindowOp>(4);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library(),
            bridge,
            crate::route_builder(),
        ));
        tokio::spawn(async move {
            while let Some(op) = rx.recv().await {
                if let DesktopWindowOp::GenerateWireguardKey { id, reply } = op {
                    let outcome = match id.as_str() {
                        "gw-1" => Ok(WireguardKeyOutcome::Generated(Box::new(
                            crate::GatewayEntry {
                                id,
                                url: "https://gw.chan.app".into(),
                                label: String::new(),
                                enabled: true,
                                status: crate::GatewayStatus::Disconnected,
                                pending_signin: false,
                                devserver_count: 0,
                                last_error: None,
                                wireguard: None,
                                wireguard_status: None,
                                wireguard_ingresses: Vec::new(),
                                wireguard_public_key: Some(
                                    "xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=".into(),
                                ),
                                wireguard_enrolled: false,
                            },
                        ))),
                        "gw-plain" => Ok(WireguardKeyOutcome::NotOffered),
                        "gw-ghost" => Ok(WireguardKeyOutcome::NotFound),
                        _ => Err("gateway discovery failed: offline".to_string()),
                    };
                    let _ = reply.send(outcome);
                }
            }
        });
        let router = launcher_router(host, None, None);
        let (status, body) = post(&router, "/api/library/gateways/gw-1/wireguard-key").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entry: crate::GatewayEntry = serde_json::from_str(&body).unwrap();
        assert_eq!(
            entry.wireguard_public_key.as_deref(),
            Some("xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=")
        );
        assert!(!entry.wireguard_enrolled);
        let (status, body) = post(&router, "/api/library/gateways/gw-plain/wireguard-key").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            serde_json::json!({"error": "this gateway does not enroll WireGuard peers"})
                .to_string()
        );
        let (status, body) = post(&router, "/api/library/gateways/gw-ghost/wireguard-key").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            serde_json::json!({"error": "gateway not found"}).to_string()
        );
        let (status, body) = post(&router, "/api/library/gateways/gw-down/wireguard-key").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body,
            serde_json::json!({"error": "gateway discovery failed: offline"}).to_string()
        );
    }

    #[tokio::test]
    async fn devserver_workspace_open_forwards_terminal_start_intent() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DesktopWindowOp>(1);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library(),
            bridge,
            crate::route_builder(),
        ));
        let router = launcher_router(host, None, None);
        for (body, expected) in [
            (r#"{"path":"/remote/ws","start_terminal":true}"#, true),
            (r#"{"path":"/remote/ws"}"#, false),
        ] {
            let app = router.clone();
            let request = tokio::spawn(async move {
                send(
                    &app,
                    "POST",
                    "/api/library/devservers/ds1/workspaces/open",
                    Some(body),
                )
                .await
            });
            let Some(DesktopWindowOp::OpenDevserverWorkspace {
                id,
                path,
                start_terminal,
                reply,
            }) = rx.recv().await
            else {
                panic!("expected workspace open op");
            };
            assert_eq!(id, "ds1");
            assert_eq!(path, "/remote/ws");
            assert_eq!(start_terminal, expected);
            reply.send(Ok(())).unwrap();
            assert_eq!(request.await.unwrap().0, StatusCode::NO_CONTENT);
        }
    }

    #[tokio::test]
    async fn close_discards_a_saved_local_row_even_without_a_live_native_window() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DesktopWindowOp>(4);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library(),
            bridge,
            crate::route_builder(),
        ));
        let store = tempfile::tempdir().unwrap();
        host.install_window_registry(
            Arc::new(WindowRegistry::open(store.path().join("windows.json"))),
            "local".into(),
        );
        let id = host
            .mint_window(chan_library::windows::WindowKind::Terminal, None)
            .expect("mint")
            .window_id;
        let route_discard_id = host
            .mint_window(chan_library::windows::WindowKind::Terminal, None)
            .expect("mint route discard")
            .window_id;
        let desktop_discard_id = id.clone();
        let desktop_host = Arc::clone(&host);
        tokio::spawn(async move {
            while let Some(op) = rx.recv().await {
                if let DesktopWindowOp::Close { id, reply } = op {
                    let destroyed = id == "desktop-only";
                    if id == desktop_discard_id {
                        // The real desktop discards the row before discovering
                        // that a hidden/offline window has no native webview.
                        let _ = desktop_host.discard_window(&id).expect("desktop discard");
                    }
                    let _ = reply.send(Ok(destroyed));
                }
            }
        });
        let router = launcher_router(host.clone(), None, None);
        let (status, _) = post(&router, &format!("/api/library/windows/{id}/close")).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(host
            .assemble_window_records()
            .iter()
            .all(|record| record.window_id != id));

        let (status, _) = post(&router, "/api/library/windows/desktop-only/close").await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = post(
            &router,
            &format!("/api/library/windows/{route_discard_id}/close"),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(host
            .assemble_window_records()
            .iter()
            .all(|record| record.window_id != route_discard_id));

        let (status, _) = post(&router, "/api/library/windows/nope/close").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn live_terminal_count_route_reports_known_zero_unknown_remote_and_missing() {
        let store = tempfile::tempdir().unwrap();
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        host.install_window_registry(
            Arc::new(WindowRegistry::open(store.path().join("windows.json"))),
            "local".into(),
        );
        let mut config = super::tenant_config("127.0.0.1:0".parse().unwrap(), "/terminal");
        config.no_token = true;
        host.open_terminal_session(config, None, None)
            .await
            .expect("mount terminal tenant");
        let live = host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint live window");
        let idle = host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint idle window");

        let terminal = host.clone().router();
        let create = serde_json::json!({
            "name": "counted",
            "command": "sh",
            "window_id": live.window_id,
        })
        .to_string();
        let (status, _) = send(&terminal, "POST", "/terminal/api/terminals", Some(&create)).await;
        assert_eq!(status, StatusCode::CREATED);

        host.install_devserver_feed(Arc::new(RemoteWindowFeed(WindowRecord {
            window_id: "w-remote".into(),
            library_id: "lib-remote".into(),
            kind: WindowKind::Terminal,
            title: "Terminal Window 1".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
            token: "remote-token".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        })));
        let router = launcher_router(host, None, None);

        for (window_id, expected) in [
            (live.window_id.as_str(), serde_json::json!(1)),
            (idle.window_id.as_str(), serde_json::json!(0)),
            ("w-remote", serde_json::Value::Null),
        ] {
            let (status, body) = send(
                &router,
                "GET",
                &format!("/api/library/windows/{window_id}/live-terminals"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "window {window_id}");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["count"], expected, "window {window_id}");
        }

        let (status, _) = send(
            &router,
            "GET",
            "/api/library/windows/missing/live-terminals",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn label_for_an_aggregated_remote_window_crosses_the_desktop_bridge() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DesktopWindowOp>(1);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library(),
            bridge,
            crate::route_builder(),
        ));
        let store = tempfile::tempdir().unwrap();
        host.install_window_registry(
            Arc::new(WindowRegistry::open(store.path().join("windows.json"))),
            "local".into(),
        );
        host.install_devserver_feed(Arc::new(RemoteWindowFeed(WindowRecord {
            window_id: "w-remote".into(),
            library_id: "lib-remote".into(),
            kind: WindowKind::Workspace,
            title: "project Window 1".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: Some("/srv/project".into()),
            prefix: "/workspace-project".into(),
            token: "token".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        })));
        let received = tokio::spawn(async move {
            let Some(DesktopWindowOp::SetWindowLabel { id, label, reply }) = rx.recv().await else {
                panic!("expected SetWindowLabel");
            };
            assert_eq!(id, "w-remote");
            assert_eq!(label, "remote caption");
            let _ = reply.send(Ok(()));
        });
        let router = launcher_router(host, None, None);
        let (status, _) = send(
            &router,
            "PUT",
            "/api/library/windows/w-remote/label",
            Some(r#"{"label":" remote caption "}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        received.await.unwrap();
    }

    #[tokio::test]
    async fn visibility_route_sets_persisted_hidden() {
        // The /visibility route persists the field directly (no desktop
        // bridge) and the feed reflects it. Install a registry + mint a window.
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let store = tempfile::tempdir().unwrap();
        host.install_window_registry(
            Arc::new(chan_library::windows::WindowRegistry::open(
                store.path().join("windows.json"),
            )),
            "local".into(),
        );
        let id = host
            .mint_window(chan_library::windows::WindowKind::Terminal, None)
            .expect("mint")
            .window_id;
        let router = launcher_router(host, None, None);
        let vis = format!("/api/library/windows/{id}/visibility");

        // Bury → 204; the feed surfaces hidden=true.
        let (status, _) = send(&router, "POST", &vis, Some(r#"{"hidden":true}"#)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "bury");
        let (status, body) = send(&router, "GET", "/api/library/windows", None).await;
        assert_eq!(status, StatusCode::OK);
        let feed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let row = feed
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["window_id"] == id)
            .expect("window in feed");
        assert_eq!(row["hidden"], true, "hidden surfaced on the wire");

        // Unbury → 204; hidden omitted from the wire (skip-if-default).
        let (status, _) = send(&router, "POST", &vis, Some(r#"{"hidden":false}"#)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "unbury");
        let (_, body) = send(&router, "GET", "/api/library/windows", None).await;
        let feed: serde_json::Value = serde_json::from_str(&body).unwrap();
        let row = feed
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["window_id"] == id)
            .unwrap();
        assert!(row.get("hidden").is_none(), "visible window omits hidden");

        // Unknown id → 404.
        let (status, _) = send(
            &router,
            "POST",
            "/api/library/windows/nope/visibility",
            Some(r#"{"hidden":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unknown id");
    }

    /// Setting the colour fires the dedicated `local_color_notify` (the
    /// signal `local-color/watch` awaits) AND the new value is immediately
    /// readable. The WS push loop (`watch_local_color`) is a line-for-line mirror
    /// of the window watch; this covers the new wiring (set ⇒ broadcast signal ⇒
    /// fresh read) without a WS-client dep the chan-server test harness lacks.
    #[tokio::test]
    async fn set_local_color_fires_notify_and_is_readable() {
        struct MemColor(std::sync::Mutex<Option<String>>);
        impl chan_library::LocalColorStore for MemColor {
            fn get(&self) -> Option<String> {
                self.0.lock().unwrap().clone()
            }
            fn set(&self, color: Option<String>) -> Result<(), String> {
                *self.0.lock().unwrap() = color;
                Ok(())
            }
        }
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        host.install_local_color_store(Arc::new(MemColor(std::sync::Mutex::new(None))));
        let router = launcher_router(host.clone(), None, None);

        // Arm the colour-change waiter BEFORE the set (notify_waiters has no
        // permit, so the waiter must exist first -- same ordering the watch uses).
        let notify = host.local_color_notify();
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (status, _) = send(
            &router,
            "PUT",
            "/api/library/local-color",
            Some(r##"{"color":"#ff00ff"}"##),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "set colour");

        // The dedicated notify fired (so a watcher would re-push).
        tokio::time::timeout(std::time::Duration::from_millis(500), notified)
            .await
            .expect("local_color_notify fired on set");

        // The new colour is immediately readable (what the watch re-sends).
        let (status, body) = send(&router, "GET", "/api/library/local-color", None).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["color"], "#ff00ff");
    }

    #[tokio::test]
    async fn open_and_hide_without_a_desktop_are_409_no_desktop() {
        // The default host has no `window_ops` sender (standalone / devserver):
        // dispatch refuses with NO_DESKTOP, which the route maps to 409.
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let router = launcher_router(host, None, None);
        for verb in ["open", "hide"] {
            let (status, body) = post(&router, &format!("/api/library/windows/w-1/{verb}")).await;
            assert_eq!(status, StatusCode::CONFLICT, "{verb}");
            assert_eq!(
                body,
                serde_json::json!({"error":NO_DESKTOP}).to_string(),
                "{verb}"
            );
        }
        // Connect is inert without a desktop too -- 409 NO_DESKTOP, so the
        // launcher button is safe to show even where it can't act.
        let (status, body) = post(&router, "/api/library/devservers/ds1/connect").await;
        assert_eq!(status, StatusCode::CONFLICT, "connect");
        assert_eq!(
            body,
            serde_json::json!({"error":NO_DESKTOP}).to_string(),
            "connect"
        );
        for method in ["PUT", "DELETE"] {
            let (status, body) = send(
                &router,
                method,
                "/api/library/devservers/gw%3A1%3Aalice%3Adev/native-trust",
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "native trust {method}");
            assert_eq!(
                body,
                serde_json::json!({"error":NO_DESKTOP}).to_string(),
                "native trust {method}"
            );
        }
        // The new devserver bridge ops are inert without a desktop too -- 409
        // NO_DESKTOP, so the launcher's row buttons are safe to show everywhere.
        for uri in [
            "/api/library/devservers/ds1/disconnect",
            "/api/library/devservers/ds1/terminal",
        ] {
            let (status, body) = post(&router, uri).await;
            assert_eq!(status, StatusCode::CONFLICT, "{uri}");
            assert_eq!(
                body,
                serde_json::json!({"error":NO_DESKTOP}).to_string(),
                "{uri}"
            );
        }
        // Gateway connect/disconnect and key generation are inert without a
        // desktop. The 409 envelope's error sentence distinguishes it from the
        // live_terminals discriminator in the typed 409.
        for uri in [
            "/api/library/gateways/gw-1/connect",
            "/api/library/gateways/gw-1/disconnect",
            "/api/library/gateways/gw-1/wireguard-key",
        ] {
            let (status, body) = post(&router, uri).await;
            assert_eq!(status, StatusCode::CONFLICT, "{uri}");
            assert_eq!(
                body,
                serde_json::json!({"error":NO_DESKTOP}).to_string(),
                "{uri}"
            );
        }
        let (status, body) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/open",
            Some(r#"{"path":"/remote/ws"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "workspaces/open");
        assert_eq!(
            body,
            serde_json::json!({"error":NO_DESKTOP}).to_string(),
            "workspaces/open"
        );
        for uri in [
            "/api/library/devservers/ds1/workspaces/on",
            "/api/library/devservers/ds1/workspaces/off",
            "/api/library/devservers/ds1/workspaces/forget",
        ] {
            let (status, body) = send(&router, "POST", uri, Some(r#"{"prefix":"myws"}"#)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{uri}");
            assert_eq!(
                body,
                serde_json::json!({"error": NO_DESKTOP}).to_string(),
                "{uri}"
            );
        }
        // Pick-folder is inert without a desktop too -- 409 NO_DESKTOP, so the
        // launcher falls back to plain text entry.
        let (status, body) = post(&router, "/api/library/fs/pick-folder").await;
        assert_eq!(status, StatusCode::CONFLICT, "pick-folder");
        assert_eq!(
            body,
            serde_json::json!({"error": NO_DESKTOP}).to_string(),
            "pick-folder"
        );
    }

    /// Native trust is a desktop-bridge op, and no gate in front of it tells
    /// the owner from a grantee: every caller reaches the bridge guard, which
    /// answers 409 on a surface with no desktop.
    #[tokio::test]
    async fn native_trust_mutation_reaches_the_desktop_guard_for_every_caller() {
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let router = launcher_router(host, None, None);

        for method in ["PUT", "DELETE"] {
            for caller in Caller::ALL {
                let (status, body) = send_as(
                    &router,
                    caller,
                    method,
                    "/api/library/devservers/gw%3A1%3Aalice%3Adev/native-trust",
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::CONFLICT, "{caller:?} {method}");
                assert_eq!(
                    body,
                    serde_json::json!({"error":NO_DESKTOP}).to_string(),
                    "{caller:?} {method}"
                );
            }
        }
    }

    #[tokio::test]
    async fn tunnel_legs_are_refused_for_a_non_owner_gateway_role() {
        // Both legs are GET, so the mutation gate does not cover them and a
        // tunnel-origin request bypasses the launcher bearer. The owner-desktop
        // gate refuses a grantee from attaching either leg; it does not stop a
        // grantee's shell from sending the window-addressed trigger.
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let router = launcher_router(host, None, None);

        for uri in [
            "/api/library/tunnel/control?tunnel=tun-1",
            "/api/library/tunnel/conn?tunnel=tun-1&conn=c0",
        ] {
            let request = Request::builder()
                .method("GET")
                .uri(uri)
                .extension(
                    crate::route_authority::test_support::Caller::Grantee
                        .origin()
                        .expect("a tunnel caller"),
                )
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&body),
                r#"{"error":"reverse tunnels are not available for this gateway role"}"#,
                "{uri}"
            );

            // A local request carries no tunnel origin, so the gate must pass
            // it through. It lands on the `WebSocketUpgrade` extractor, which
            // rejects this plain GET as a bad request: not the gate's 403, and
            // proof the gate does not over-block the loopback surface.
            let request = Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    /// The value of the `chan-launcher-surface` meta an index page carries.
    fn surface_meta(page: &str) -> Option<&str> {
        let (_, rest) = page.split_once(r#"<meta name="chan-launcher-surface" content=""#)?;
        rest.split_once('"').map(|(value, _)| value)
    }

    /// A grant is all-or-nothing, so the launcher shell advertises the
    /// router's own surface whoever asks: a grantee gets the owner's mutable
    /// `devserver` surface, and the SPA shows it the owner's controls. The
    /// meta is injected only when the launcher bundle is built; without one,
    /// every caller still gets the same answer.
    #[tokio::test]
    async fn a_grantee_gets_the_full_launcher_surface_meta() {
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let bound = std::sync::OnceLock::new();
        bound.set("127.0.0.1:8080".parse().unwrap()).unwrap();
        let bearer = Arc::new(std::sync::RwLock::new("launcher-bearer".to_string()));
        let router = launcher_router(host, Some(bearer), Some(Arc::new(bound)));

        let (local_status, local_page) = send_as(&router, Caller::Local, "GET", "/", None).await;
        if local_status == StatusCode::OK {
            assert_eq!(surface_meta(&local_page), Some("devserver"));
        }
        for caller in Caller::ALL {
            let (status, page) = send_as(&router, caller, "GET", "/", None).await;
            assert_eq!(status, local_status, "{caller:?}");
            assert_eq!(
                surface_meta(&page),
                surface_meta(&local_page),
                "{caller:?} got a different launcher surface"
            );
            assert_eq!(page, local_page, "{caller:?}");
        }
    }

    /// A grantee manages the library's windows as the owner does: mint, label,
    /// hide, show and discard.
    #[tokio::test]
    async fn a_grantee_manages_library_windows_like_the_owner() {
        for caller in Caller::ALL {
            let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
            let store = tempfile::tempdir().unwrap();
            host.install_window_registry(
                Arc::new(WindowRegistry::open(store.path().join("windows.json"))),
                "local".into(),
            );
            let router = launcher_router(host, None, None);

            let (status, body) = send_as(
                &router,
                caller,
                "POST",
                "/api/library/windows",
                Some(r#"{"kind":"terminal"}"#),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{caller:?} mint: {body}");
            let minted: serde_json::Value = serde_json::from_str(&body).unwrap();
            let id = minted["window_id"].as_str().expect("window id").to_string();
            for (method, uri, json, expected) in [
                (
                    "PUT",
                    format!("/api/library/windows/{id}/label"),
                    Some(r#"{"label":"shared"}"#),
                    StatusCode::NO_CONTENT,
                ),
                (
                    "POST",
                    format!("/api/library/windows/{id}/visibility"),
                    Some(r#"{"hidden":true}"#),
                    StatusCode::NO_CONTENT,
                ),
                (
                    "POST",
                    format!("/api/library/windows/{id}/visibility"),
                    Some(r#"{"hidden":false}"#),
                    StatusCode::NO_CONTENT,
                ),
                (
                    "DELETE",
                    format!("/api/library/windows/{id}"),
                    None,
                    StatusCode::NO_CONTENT,
                ),
            ] {
                let (status, body) = send_as(&router, caller, method, &uri, json).await;
                assert_eq!(status, expected, "{caller:?} {method} {uri}: {body}");
            }
        }
    }

    /// The reverse-tunnel leg gate admits only the owner's desktop or phone
    /// session. The owner on a browser session and a grantee are refused
    /// before the upgrade; the owner's apps and a local caller reach the
    /// `WebSocketUpgrade` extractor, which rejects a plain GET. This test does
    /// not exercise the separate window-addressed trigger.
    #[tokio::test]
    async fn only_the_owners_apps_and_a_local_caller_reach_the_reverse_tunnel_legs() {
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let router = launcher_router(host, None, None);
        for uri in [
            "/api/library/tunnel/control?tunnel=tun-1",
            "/api/library/tunnel/conn?tunnel=tun-1&conn=c0",
        ] {
            for caller in Caller::ALL {
                let (status, body) = send_as(&router, caller, "GET", uri, None).await;
                if matches!(
                    caller,
                    Caller::Local | Caller::DesktopOwner | Caller::MobileOwner
                ) {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{caller:?} {uri}: {body}");
                } else {
                    assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?} {uri}");
                    assert_eq!(
                        body,
                        r#"{"error":"reverse tunnels are not available for this gateway role"}"#,
                        "{caller:?} {uri}"
                    );
                }
            }
        }
    }

    /// A tunnel's state answers the owner's apps and a local caller, and is
    /// refused to every other caller as the legs are.
    #[tokio::test]
    async fn only_the_owners_apps_and_a_local_caller_read_a_tunnels_state() {
        let host = Arc::new(WorkspaceHost::new(library(), crate::route_builder()));
        let router = launcher_router(host, None, None);
        let uri = "/api/library/tunnel/state?tunnel=tun-1";
        for caller in Caller::ALL {
            let (status, body) = send_as(&router, caller, "GET", uri, None).await;
            if matches!(
                caller,
                Caller::Local | Caller::DesktopOwner | Caller::MobileOwner
            ) {
                assert_eq!(status, StatusCode::OK, "{caller:?}: {body}");
                assert_eq!(body, r#"{"state":"ended"}"#, "{caller:?}");
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?}");
                assert_eq!(
                    body, r#"{"error":"reverse tunnels are not available for this gateway role"}"#,
                    "{caller:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn devserver_workspace_off_force_confirm_round_trip() {
        // A fake desktop that mirrors the live-terminals guard: an UNforced off
        // replies NeedsForce(count); an on, or a forced off, replies Done.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DesktopWindowOp>(4);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library(),
            bridge,
            crate::route_builder(),
        ));
        tokio::spawn(async move {
            while let Some(op) = rx.recv().await {
                match op {
                    DesktopWindowOp::SetDevserverWorkspaceOn {
                        on, force, reply, ..
                    } => {
                        let outcome = if !on && !force {
                            SetWorkspaceOnOutcome::NeedsForce {
                                active_terminals: 2,
                            }
                        } else {
                            SetWorkspaceOnOutcome::Done {
                                workspace: on.then(|| devserver_row("myws", true, None)),
                            }
                        };
                        let _ = reply.send(Ok(outcome));
                    }
                    DesktopWindowOp::ForgetDevserverWorkspace { force, reply, .. } => {
                        let outcome = if !force {
                            SetWorkspaceOnOutcome::NeedsForce {
                                active_terminals: 2,
                            }
                        } else {
                            SetWorkspaceOnOutcome::Done { workspace: None }
                        };
                        let _ = reply.send(Ok(outcome));
                    }
                    _ => {}
                }
            }
        });
        let router = launcher_router(host, None, None);
        // Unforced off with live terminals → 409 + the distinguishable
        // live-terminals body the launcher confirms against.
        let (status, body) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/off",
            Some(r#"{"prefix":"myws"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "unforced off");
        assert_eq!(
            body,
            r#"{"error":"workspace has 2 live terminal session(s); close them or force","code":"live_terminals","active_terminals":2}"#,
            "needs-force body"
        );
        // Retried with force:true → force-off → 204.
        let (status, _) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/off",
            Some(r#"{"prefix":"myws","force":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "forced off");
        // On never blocks on terminals → 200 with the row (force irrelevant).
        let (status, _) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/on",
            Some(r#"{"prefix":"myws"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on");
        // Forget shares the same refusal body and force retry contract.
        let (status, body) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/forget",
            Some(r#"{"prefix":"myws"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "unforced forget");
        assert_eq!(
            body,
            r#"{"error":"workspace has 2 live terminal session(s); close them or force","code":"live_terminals","active_terminals":2}"#,
            "needs-force body"
        );
        let (status, _) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/forget",
            Some(r#"{"prefix":"myws","force":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "forced forget");
    }

    #[tokio::test]
    async fn devserver_workspace_on_answers_200_with_the_row() {
        // A fake desktop that answers a turn-on with the row the devserver
        // returned: `healthy` mounts cleanly, `broken` mounts but reports its
        // root unavailable. Off and forget share the dispatcher and keep 204.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DesktopWindowOp>(4);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library(),
            bridge,
            crate::route_builder(),
        ));
        tokio::spawn(async move {
            while let Some(op) = rx.recv().await {
                match op {
                    DesktopWindowOp::SetDevserverWorkspaceOn { prefix, reply, .. } => {
                        let workspace = match prefix.as_str() {
                            "broken" => devserver_row("broken", true, Some("root is gone")),
                            other => devserver_row(other, true, None),
                        };
                        let _ = reply.send(Ok(SetWorkspaceOnOutcome::Done {
                            workspace: Some(workspace),
                        }));
                    }
                    DesktopWindowOp::ForgetDevserverWorkspace { reply, .. } => {
                        let _ = reply.send(Ok(SetWorkspaceOnOutcome::Done { workspace: None }));
                    }
                    _ => {}
                }
            }
        });
        let router = launcher_router(host, None, None);

        let (status, body) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/on",
            Some(r#"{"prefix":"healthy"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on a healthy workspace");
        let row: LauncherWorkspace =
            serde_json::from_str(&body).expect("on answers a launcher row");
        assert_eq!(row.prefix, "healthy");
        assert_eq!(row.devserver_id.as_deref(), Some("ds1"));
        assert!(row.on);
        assert_eq!(row.status, WorkspaceStatus::Running);
        assert_eq!(row.error, None);

        // A degraded mount is the answer's point: the caller reads the condition
        // off the row instead of refetching to learn it.
        let (status, body) = send(
            &router,
            "POST",
            "/api/library/devservers/ds1/workspaces/on",
            Some(r#"{"prefix":"broken"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "on an unavailable workspace");
        let row: LauncherWorkspace =
            serde_json::from_str(&body).expect("on answers a launcher row");
        assert_eq!(row.prefix, "broken");
        assert!(row.on, "a degraded mount stays on");
        assert_eq!(row.status, WorkspaceStatus::Unavailable);
        assert_eq!(row.error.as_deref(), Some("root is gone"));

        // Off and forget ride the same dispatcher and outcome; their contract
        // does not move.
        for uri in [
            "/api/library/devservers/ds1/workspaces/off",
            "/api/library/devservers/ds1/workspaces/forget",
        ] {
            let (status, body) = send(
                &router,
                "POST",
                uri,
                Some(r#"{"prefix":"healthy","force":true}"#),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
            assert!(body.is_empty(), "{uri} answers no body");
        }
    }
}

#[cfg(test)]
mod refusal_envelopes {
    use super::*;
    use axum::body::to_bytes;
    use chan_workspace::Library;
    use std::sync::RwLock;
    use tower::ServiceExt;

    fn host() -> (tempfile::TempDir, Arc<WorkspaceHost>) {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open_at(dir.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(library, crate::route_builder()));
        (dir, host)
    }

    async fn send(
        app: &Router,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        app.clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    pub(super) async fn assert_refusal(response: Response, status: StatusCode, message: &str) {
        assert_eq!(response.status(), status, "refusal status");
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json")),
            "refusal content type"
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            bytes.as_ref(),
            serde_json::to_vec(&serde_json::json!({"error": message})).unwrap(),
            "refusal envelope"
        );
    }

    fn mutable_app(host: Arc<WorkspaceHost>) -> Router {
        let address = std::sync::OnceLock::new();
        address.set("127.0.0.1:9605".parse().unwrap()).unwrap();
        launcher_router(host, None, Some(Arc::new(address)))
    }

    #[tokio::test]
    async fn workspace_add_prefix() {
        assert_refusal(
            add_workspace_prefix_error(crate::Error::Config("invalid prefix segment".into())),
            StatusCode::BAD_REQUEST,
            "config: invalid prefix segment",
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_add_registration_task() {
        let error = tokio::spawn(async { panic!("registration aborted") })
            .await
            .unwrap_err();
        let message = format!("workspace registration task failed: {error}");
        assert_refusal(
            workspace_registration_task_error(error),
            StatusCode::INTERNAL_SERVER_ERROR,
            &message,
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_add_registration() {
        let (dir, host) = host();
        let root = dir.path().join("missing");
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/workspaces",
                Some(serde_json::json!({"path":root})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            &format!("workspace root does not exist: {}", root.display()),
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_add_stopping() {
        let (dir, host) = host();
        host.shutdown_all().await.unwrap();
        let root = dir.path();
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/workspaces",
                Some(serde_json::json!({"path":root})),
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE,
            &format!(
                "the workspace host is shutting down; {} was not mounted",
                chan_workspace::paths::canonicalize_normalized(root).display()
            ),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_add_mount() {
        let (dir, host) = host();
        let root = dir.path().join("notes");
        std::fs::create_dir(&root).unwrap();
        host.library().register_workspace(&root).unwrap();
        let _foreign = super::devserver_route_tests::hold_foreign_lock(host.library(), &root);
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/workspaces",
                Some(serde_json::json!({"path":root})),
            )
            .await,
            StatusCode::CONFLICT,
            "This workspace is open in another chan process. Quit it and try again.",
        )
        .await;
    }

    fn registered_root(host: &WorkspaceHost, root: &Path) -> String {
        let row = host.library().register_workspace(root).unwrap();
        registered_workspace_prefix(&row.root_path).unwrap()
    }

    #[tokio::test]
    async fn workspace_on_missing() {
        let (_dir, host) = host();
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/workspaces/missing/on",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "workspace not found",
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_on_stopping() {
        let (dir, host) = host();
        let prefix = registered_root(&host, dir.path());
        host.shutdown_all().await.unwrap();
        let sentence = format!(
            "the workspace host is shutting down; {} was not mounted",
            chan_workspace::paths::canonicalize_normalized(dir.path()).display()
        );
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                &format!("/api/library/workspaces{prefix}/on"),
                None,
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE,
            &sentence,
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_on_open() {
        let (dir, host) = host();
        let root = dir.path().join("notes");
        std::fs::create_dir(&root).unwrap();
        let prefix = registered_root(&host, &root);
        // The route names the row's canonical root. Resolve it before the
        // removal: a missing path canonicalizes to itself.
        let sentence = format!(
            "chan-workspace: workspace root does not exist: {}",
            chan_workspace::paths::canonicalize_normalized(&root).display()
        );
        std::fs::remove_dir(&root).unwrap();
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                &format!("/api/library/workspaces{prefix}/on"),
                None,
            )
            .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            &sentence,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_on_locked() {
        let (dir, host) = host();
        let prefix = registered_root(&host, dir.path());
        let _foreign = super::devserver_route_tests::hold_foreign_lock(host.library(), dir.path());
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                &format!("/api/library/workspaces{prefix}/on"),
                None,
            )
            .await,
            StatusCode::CONFLICT,
            "This workspace is open in another chan process. Quit it and try again.",
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_off_missing() {
        let (_dir, host) = host();
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/workspaces/missing/off",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "workspace not found",
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_off_host() {
        assert_refusal(
            workspace_off_error(
                crate::Error::Config("workspace host lock poisoned".into()),
                Path::new("/srv/notes"),
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
            "config: workspace host lock poisoned",
        )
        .await;
    }

    #[tokio::test]
    async fn workspace_remove_missing() {
        let (_dir, host) = host();
        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                "/api/library/workspaces/missing",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "workspace not found",
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_remove_locked() {
        let (dir, host) = host();
        let prefix = registered_root(&host, dir.path());
        let _foreign = super::devserver_route_tests::hold_foreign_lock(host.library(), dir.path());
        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                &format!("/api/library/workspaces{prefix}"),
                None,
            )
            .await,
            StatusCode::CONFLICT,
            "This workspace is open in another chan process. Quit it and try again.",
        )
        .await;
    }

    /// Two mounted workspaces, the first under a root whose parent is a
    /// link that was then pointed at the second one's folder, so the root
    /// the first row stores resolves into the second workspace.
    #[cfg(unix)]
    struct RelinkedOntoAnother {
        /// The prefix the launcher's routes name the first row by.
        prefix: String,
        /// The root the first row stores.
        stored: PathBuf,
        /// The folder the first workspace is mounted from.
        folder: PathBuf,
        /// The root the second row stores, which is its folder.
        other: PathBuf,
        _dirs: [tempfile::TempDir; 2],
    }

    #[cfg(unix)]
    impl RelinkedOntoAnother {
        async fn new(host: &WorkspaceHost) -> Self {
            let holder = tempfile::tempdir().unwrap();
            let parent = holder.path().join("parent");
            std::fs::create_dir_all(parent.join("ws")).unwrap();
            let prefix = registered_root(host, &parent.join("ws"));
            let stored = host
                .library()
                .list_workspaces()
                .into_iter()
                .map(|row| row.root_path)
                .find(|root| {
                    registered_workspace_prefix(root).ok().as_deref() == Some(prefix.as_str())
                })
                .expect("the relinked row");
            let link = stored.parent().expect("the linked parent").to_path_buf();
            let moved = holder.path().join("moved");
            std::fs::rename(&link, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &link).unwrap();
            let folder = std::fs::canonicalize(moved.join("ws")).unwrap();
            let other_holder = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(other_holder.path().join("ws")).unwrap();
            let other = host
                .library()
                .register_workspace(&other_holder.path().join("ws"))
                .unwrap()
                .root_path;
            for (root, at) in [(&stored, "/ws"), (&other, "/other")] {
                host.open_registered_workspace(
                    root,
                    chan_library::ServeConfig {
                        addr: "127.0.0.1:0".parse().unwrap(),
                        no_token: true,
                        prefix: at.into(),
                        idle_timeout: None,
                        open_browser: false,
                        search_aggression: None,
                        settings_disabled: false,
                        verbose: false,
                    },
                )
                .await
                .expect("mount a workspace");
            }
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(other_holder.path(), &link).unwrap();
            Self {
                prefix,
                stored,
                folder,
                other,
                _dirs: [holder, other_holder],
            }
        }
    }

    /// Whether a registry row of `host` stores `root`.
    #[cfg(unix)]
    fn row_stores(host: &WorkspaceHost, root: &Path) -> bool {
        host.library()
            .list_workspaces()
            .iter()
            .any(|row| row.root_path == root)
    }

    /// A delete of a workspace whose stored root was pointed at another
    /// registered workspace's folder while it was mounted removes that
    /// workspace and leaves the other one registered and mounted.
    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_remove_of_a_row_relinked_onto_another_workspace_leaves_that_workspace() {
        let (_dir, host) = host();
        let fixture = RelinkedOntoAnother::new(&host).await;

        let status = send(
            &mutable_app(host.clone()),
            "DELETE",
            &format!("/api/library/workspaces{}", fixture.prefix),
            None,
        )
        .await
        .status();

        assert!(
            host.mounted_root(&fixture.other).is_some(),
            "the delete closed another workspace: {status}"
        );
        assert!(
            row_stores(&host, &fixture.other),
            "the delete unregistered another workspace: {status}"
        );
        assert!(
            !row_stores(&host, &fixture.stored),
            "the delete left the workspace it names registered: {status}"
        );
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    /// An off of such a row takes its own workspace down and leaves it
    /// registered, and leaves the other one registered and mounted.
    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_off_of_a_row_relinked_onto_another_workspace_leaves_that_workspace() {
        let (_dir, host) = host();
        let fixture = RelinkedOntoAnother::new(&host).await;

        let status = send(
            &mutable_app(host.clone()),
            "POST",
            &format!("/api/library/workspaces{}/off", fixture.prefix),
            None,
        )
        .await
        .status();

        assert!(
            host.mounted_root(&fixture.other).is_some(),
            "the off closed another workspace: {status}"
        );
        assert!(
            host.mounted_root(&fixture.folder).is_none(),
            "the off left the workspace it names mounted: {status}"
        );
        assert!(
            row_stores(&host, &fixture.other) && row_stores(&host, &fixture.stored),
            "the off unregistered a workspace: {status}"
        );
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[test]
    fn workspace_remove_unregistered() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (dir, host) = host();
            let prefix = registered_root(&host, dir.path());
            // Hold the filesystem hop so the row disappears after the route's
            // lookup and before the host's unregister, without a timing race.
            let (release, held) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                held.recv().unwrap();
            });
            let app = mutable_app(host.clone());
            let path = format!("/api/library/workspaces{prefix}");
            let mut request = Box::pin(send(&app, "DELETE", &path, None));
            assert!(futures::poll!(&mut request).is_pending());
            assert!(host
                .library()
                .unregister_workspace(
                    dir.path(),
                    chan_workspace::UnsavedText::Refuse,
                    &crate::settle_recovery_records
                )
                .unwrap());
            release.send(()).unwrap();
            blocker.await.unwrap();
            assert_refusal(request.await, StatusCode::NOT_FOUND, "workspace not found").await;
        });
    }

    struct RefusingRegistry;

    macro_rules! refusing_registry {
        ($registry:path, $input:ty, $entry:ty) => {
            impl $registry for RefusingRegistry {
                fn list(&self) -> Vec<$entry> {
                    Vec::new()
                }
                fn add(&self, _input: $input) -> Result<$entry, String> {
                    Err("registry rejected addition".into())
                }
                fn update(&self, id: &str, _input: $input) -> Result<Option<$entry>, String> {
                    if id == "missing" {
                        Ok(None)
                    } else {
                        Err("registry rejected update".into())
                    }
                }
                fn remove(&self, id: &str) -> Result<bool, String> {
                    if id == "missing" {
                        Ok(false)
                    } else {
                        Err("registry rejected removal".into())
                    }
                }
            }
        };
    }
    refusing_registry!(
        chan_library::DevserverRegistry,
        DevserverInput,
        DevserverEntry
    );
    refusing_registry!(chan_library::GatewayRegistry, GatewayInput, GatewayEntry);

    #[tokio::test]
    async fn devserver_add_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/devservers",
                Some(serde_json::json!({"host":"host.example", "port":8787})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "devserver registry is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_add_rejected() {
        let (_dir, host) = host();
        host.install_devserver_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/devservers",
                Some(serde_json::json!({"host":"host.example", "port":8787})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "registry rejected addition",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_update_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &mutable_app(host),
                "PUT",
                "/api/library/devservers/configured",
                Some(serde_json::json!({"host":"host.example", "port":8787})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "devserver registry is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_update_missing() {
        let (_dir, host) = host();
        host.install_devserver_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "PUT",
                "/api/library/devservers/missing",
                Some(serde_json::json!({"host":"host.example", "port":8787})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "devserver not found",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_update_rejected() {
        let (_dir, host) = host();
        host.install_devserver_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "PUT",
                "/api/library/devservers/configured",
                Some(serde_json::json!({"host":"host.example", "port":8787})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "registry rejected update",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_remove_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                "/api/library/devservers/configured",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "devserver registry is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_remove_missing() {
        let (_dir, host) = host();
        host.install_devserver_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                "/api/library/devservers/missing",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "devserver not found",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_remove_rejected() {
        let (_dir, host) = host();
        host.install_devserver_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                "/api/library/devservers/configured",
                None,
            )
            .await,
            StatusCode::BAD_REQUEST,
            "registry rejected removal",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_add_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/gateways",
                Some(serde_json::json!({"url":"https://gateway.example"})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "gateway registry is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_add_rejected() {
        let (_dir, host) = host();
        host.install_gateway_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "POST",
                "/api/library/gateways",
                Some(serde_json::json!({"url":"https://gateway.example"})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "registry rejected addition",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_update_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &mutable_app(host),
                "PUT",
                "/api/library/gateways/configured",
                Some(serde_json::json!({"url":"https://gateway.example"})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "gateway registry is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_update_missing() {
        let (_dir, host) = host();
        host.install_gateway_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "PUT",
                "/api/library/gateways/missing",
                Some(serde_json::json!({"url":"https://gateway.example"})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "gateway not found",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_update_rejected() {
        let (_dir, host) = host();
        host.install_gateway_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "PUT",
                "/api/library/gateways/configured",
                Some(serde_json::json!({"url":"https://gateway.example"})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "registry rejected update",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_remove_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                "/api/library/gateways/configured",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "gateway registry is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_remove_missing() {
        let (_dir, host) = host();
        host.install_gateway_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                "/api/library/gateways/missing",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "gateway not found",
        )
        .await;
    }

    #[tokio::test]
    async fn gateway_remove_rejected() {
        let (_dir, host) = host();
        host.install_gateway_registry(Arc::new(RefusingRegistry));
        assert_refusal(
            send(
                &mutable_app(host),
                "DELETE",
                "/api/library/gateways/configured",
                None,
            )
            .await,
            StatusCode::BAD_REQUEST,
            "registry rejected removal",
        )
        .await;
    }

    struct RefusingLocalColorStore;
    impl chan_library::LocalColorStore for RefusingLocalColorStore {
        fn get(&self) -> Option<String> {
            None
        }
        fn set(&self, _value: Option<String>) -> Result<(), String> {
            Err("store could not persist the value".into())
        }
    }

    #[tokio::test]
    async fn local_color_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &launcher_router(host, None, None),
                "PUT",
                "/api/library/local-color",
                Some(serde_json::json!({"color":"#112233"})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "local color is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn local_color_rejected() {
        let (_dir, host) = host();
        host.install_local_color_store(Arc::new(RefusingLocalColorStore));
        assert_refusal(
            send(
                &launcher_router(host, None, None),
                "PUT",
                "/api/library/local-color",
                Some(serde_json::json!({"color":"#112233"})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "store could not persist the value",
        )
        .await;
    }

    struct RefusingLocalThemeStore;
    impl chan_library::LocalThemeStore for RefusingLocalThemeStore {
        fn get(&self) -> Option<String> {
            None
        }
        fn set(&self, _value: Option<String>) -> Result<(), String> {
            Err("store could not persist the value".into())
        }
    }

    #[tokio::test]
    async fn local_theme_unavailable() {
        let (_dir, host) = host();

        assert_refusal(
            send(
                &launcher_router(host, None, None),
                "PUT",
                "/api/library/local-theme",
                Some(serde_json::json!({"theme":"dark"})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "local theme is not available on this surface",
        )
        .await;
    }

    #[tokio::test]
    async fn local_theme_rejected() {
        let (_dir, host) = host();
        host.install_local_theme_store(Arc::new(RefusingLocalThemeStore));
        assert_refusal(
            send(
                &launcher_router(host, None, None),
                "PUT",
                "/api/library/local-theme",
                Some(serde_json::json!({"theme":"dark"})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "store could not persist the value",
        )
        .await;
    }

    #[tokio::test]
    async fn window_create_required() {
        let (_dir, host) = host();
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "POST",
                "/api/library/windows",
                Some(serde_json::json!({"kind":"workspace"})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "workspace_path is required",
        )
        .await;
    }

    #[tokio::test]
    async fn window_create_root() {
        let error = crate::Error::Io(std::io::Error::other(
            "workspace host blocking task failed: resolving root ended without an answer",
        ));
        assert_refusal(
            create_window_root_error(error),
            StatusCode::INTERNAL_SERVER_ERROR,
            "io: workspace host blocking task failed: resolving root ended without an answer",
        )
        .await;
    }

    #[tokio::test]
    async fn window_create_stopped() {
        let (dir, host) = host();
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "POST",
                "/api/library/windows",
                Some(serde_json::json!({"kind":"workspace", "workspace_path":dir.path()})),
            )
            .await,
            StatusCode::CONFLICT,
            "workspace is not running; turn it on before opening a window",
        )
        .await;
    }

    #[tokio::test]
    async fn window_create_registry() {
        let (_dir, host) = host();
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "POST",
                "/api/library/windows",
                Some(serde_json::json!({"kind":"terminal"})),
            )
            .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "config: window registry not installed",
        )
        .await;
    }

    fn window_host(registry: bool) -> (tempfile::TempDir, Arc<WorkspaceHost>) {
        let (dir, host) = host();
        if registry {
            host.install_window_registry(
                Arc::new(chan_library::windows::WindowRegistry::open(
                    dir.path().join("windows.json"),
                )),
                "local".into(),
            );
        }
        (dir, host)
    }

    #[tokio::test]
    async fn native_terminal_claim_route_checks_owner_kind_and_registry_availability() {
        use chan_library::windows::{WindowKind, WindowOrigin};
        let (_dir, host) = window_host(true);
        let registry = host.window_registry().unwrap();
        let terminal = registry.create(WindowKind::Terminal, None);
        let workspace = registry.create(WindowKind::Workspace, Some("/notes".into()));
        let browser =
            registry.create_with_origin(WindowKind::Terminal, None, WindowOrigin::Browser);
        let hidden = registry.create(WindowKind::Terminal, None);
        registry.set_hidden(&hidden.window_id, true);
        let app = launcher_router(host.clone(), None, None);
        let path = |window: &str| format!("/api/library/windows/{window}/native-terminal");
        let body = serde_json::json!({"library_id":"local","native_window":"native-1"});
        let response = send(&app, "POST", &path(&terminal.window_id), Some(body.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let claim: chan_library::windows::NativeTerminalClaim =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(claim.native_window, "native-1");
        assert!(claim.pending.is_none());
        for window in [&workspace.window_id, &browser.window_id, &hidden.window_id] {
            assert_refusal(
                send(&app, "POST", &path(window), Some(body.clone())).await,
                StatusCode::CONFLICT,
                "config: native terminal window is no longer shown",
            )
            .await;
        }
        for (window, library) in [
            (&terminal.window_id, "another-host"),
            (&"missing".to_string(), "local"),
        ] {
            assert_refusal(
                send(
                    &app,
                    "POST",
                    &path(window),
                    Some(serde_json::json!({"library_id":library,"native_window":"native-2"})),
                )
                .await,
                StatusCode::GONE,
                "native terminal window no longer exists",
            )
            .await;
        }
        assert_eq!(
            registry
                .snapshot()
                .iter()
                .find(|row| row.window_id == terminal.window_id)
                .unwrap()
                .native_terminal
                .as_ref(),
            Some(&claim)
        );
        let (_dir, unavailable) = window_host(false);
        let unavailable = launcher_router(unavailable, None, None);
        assert_refusal(
            send(&unavailable, "POST", &path(&terminal.window_id), Some(body)).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "window registry unavailable",
        )
        .await;
    }

    #[tokio::test]
    async fn native_terminal_exit_route_keeps_pending_across_owner_failure_and_rejects_stale_answers(
    ) {
        use chan_library::windows::{NativeTerminalExit, WindowKind};
        let (_dir, host) = window_host(true);
        let registry = host.window_registry().unwrap();
        let row = registry.create(WindowKind::Terminal, None);
        registry
            .claim_native_terminal(&row.window_id, "native-1")
            .unwrap();
        registry.set_native_terminal_session(
            &row.window_id,
            Some(NativeTerminalExit {
                session: "ended".into(),
                generation: 7,
            }),
        );
        registry.defer_terminal_exit(
            &row.window_id,
            NativeTerminalExit {
                session: "ended".into(),
                generation: 7,
            },
        );
        let claim = registry.snapshot()[0].native_terminal.clone().unwrap();
        let app = launcher_router(host.clone(), None, None);
        let path = format!("/api/library/windows/{}/terminal-exit", row.window_id);
        assert_refusal(
            send(
                &app,
                "POST",
                &path,
                Some(serde_json::json!({"library_id":"local","claim":claim,"keep":false})),
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE,
            "config: terminal tenant unavailable",
        )
        .await;
        assert_eq!(
            registry.snapshot()[0].native_terminal.as_ref(),
            Some(&claim)
        );
        assert_refusal(
            send(
                &app,
                "POST",
                &path,
                Some(serde_json::json!({"library_id":"another-host","claim":claim,"keep":false})),
            )
            .await,
            StatusCode::CONFLICT,
            "native terminal owner changed",
        )
        .await;
        // Mounting starts the real tenant runtime; run this route case only in
        // the isolated guest, alongside the terminal lifecycle tests.
        let mut config = tenant_config("127.0.0.1:0".parse().unwrap(), "/terminal");
        config.no_token = true;
        host.open_terminal_session(config, None, None)
            .await
            .unwrap();
        registry
            .claim_native_terminal(&row.window_id, "native-2")
            .unwrap();
        for keep in [false, true] {
            assert_refusal(
                send(
                    &app,
                    "POST",
                    &path,
                    Some(serde_json::json!({"library_id":"local","claim":claim,"keep":keep})),
                )
                .await,
                StatusCode::CONFLICT,
                "native terminal exit changed",
            )
            .await;
        }
        let current = registry.snapshot()[0].native_terminal.clone().unwrap();
        assert_eq!(
            send(
                &app,
                "POST",
                &path,
                Some(serde_json::json!({"library_id":"local","claim":current,"keep":true}))
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        assert!(
            registry.snapshot()[0]
                .native_terminal
                .as_ref()
                .unwrap()
                .kept
        );
        assert_refusal(
            send(
                &app,
                "POST",
                &path,
                Some(serde_json::json!({"library_id":"local","claim":current,"keep":false})),
            )
            .await,
            StatusCode::CONFLICT,
            "native terminal exit changed",
        )
        .await;
        registry.set_native_terminal_session(
            &row.window_id,
            Some(NativeTerminalExit {
                session: "new-work".into(),
                generation: 8,
            }),
        );
        registry.defer_terminal_exit(
            &row.window_id,
            NativeTerminalExit {
                session: "new-work".into(),
                generation: 8,
            },
        );
        let current = registry.snapshot()[0].native_terminal.clone().unwrap();
        assert_eq!(
            send(
                &app,
                "POST",
                &path,
                Some(serde_json::json!({"library_id":"local","claim":current,"keep":false}))
            )
            .await
            .status(),
            StatusCode::NO_CONTENT
        );
        assert!(registry.snapshot().is_empty());
    }

    #[tokio::test]
    async fn window_discard_missing() {
        let (_dir, host) = window_host(true);
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(&app, "DELETE", "/api/library/windows/missing", None).await,
            StatusCode::NOT_FOUND,
            "window not found",
        )
        .await;
    }

    #[tokio::test]
    async fn window_discard_registry() {
        let (_dir, host) = window_host(false);
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(&app, "DELETE", "/api/library/windows/missing", None).await,
            StatusCode::NOT_FOUND,
            "window not found",
        )
        .await;
    }

    #[tokio::test]
    async fn window_visibility_missing() {
        let (_dir, host) = window_host(true);
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "POST",
                "/api/library/windows/missing/visibility",
                Some(serde_json::json!({"hidden":true})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "window not found",
        )
        .await;
    }

    #[tokio::test]
    async fn window_visibility_registry() {
        let (_dir, host) = window_host(false);
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "POST",
                "/api/library/windows/missing/visibility",
                Some(serde_json::json!({"hidden":true})),
            )
            .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "config: window registry not installed",
        )
        .await;
    }

    struct RefusalWindowFeed(WindowRecord);

    impl chan_library::DevserverFeedSource for RefusalWindowFeed {
        fn tmux_connections(&self) -> Vec<chan_library::windows::TmuxConnectionRecord> {
            Vec::new()
        }
        fn windows(&self) -> Vec<WindowRecord> {
            vec![self.0.clone()]
        }
        fn workspaces(&self) -> Vec<LauncherWorkspace> {
            Vec::new()
        }
        fn pane_color(&self, _library_id: &str) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn window_label_long() {
        let (_dir, host) = window_host(true);
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "PUT",
                "/api/library/windows/missing/label",
                Some(serde_json::json!({"label":"x".repeat(65)})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "window label must be 64 characters or fewer",
        )
        .await;
    }

    #[tokio::test]
    async fn window_label_control_character() {
        let (_dir, host) = window_host(true);
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "PUT",
                "/api/library/windows/missing/label",
                Some(serde_json::json!({"label":"line\nbreak"})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "window label cannot contain control characters",
        )
        .await;
    }

    #[tokio::test]
    async fn window_label_missing() {
        let (_dir, host) = window_host(true);
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "PUT",
                "/api/library/windows/missing/label",
                Some(serde_json::json!({"label":"caption"})),
            )
            .await,
            StatusCode::NOT_FOUND,
            "window not found",
        )
        .await;
    }

    #[tokio::test]
    async fn window_label_control() {
        let (_dir, host) = window_host(true);
        host.mint_control_window("control".into(), "remote".into(), "/terminal".into())
            .unwrap();
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "PUT",
                "/api/library/windows/control/label",
                Some(serde_json::json!({"label":"caption"})),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "control terminals cannot have a label",
        )
        .await;
    }

    #[tokio::test]
    async fn window_label_registry() {
        let (_source_dir, source) = window_host(true);
        let record = source.mint_window(WindowKind::Terminal, None).unwrap();
        let (_dir, host) = window_host(false);
        let path = format!("/api/library/windows/{}/label", record.window_id);
        host.install_devserver_feed(Arc::new(RefusalWindowFeed(record)));
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "PUT",
                &path,
                Some(serde_json::json!({"label":"caption"})),
            )
            .await,
            StatusCode::CONFLICT,
            crate::NO_DESKTOP,
        )
        .await;
    }

    #[tokio::test]
    async fn window_count_missing() {
        let (_dir, host) = host();
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(
                &app,
                "GET",
                "/api/library/windows/missing/live-terminals",
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
            "window not found",
        )
        .await;
    }

    fn bridge_host(
        registry: bool,
    ) -> (
        tempfile::TempDir,
        Arc<WorkspaceHost>,
        tokio::sync::mpsc::Receiver<DesktopWindowOp>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open_at(dir.path().join("config.toml")).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let bridge = crate::DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library,
            bridge,
            crate::route_builder(),
        ));
        if registry {
            host.install_window_registry(
                Arc::new(chan_library::windows::WindowRegistry::open(
                    dir.path().join("windows.json"),
                )),
                "local".into(),
            );
        }
        (dir, host, rx)
    }

    #[tokio::test]
    async fn window_close_refused() {
        let (_dir, host, mut rx) = bridge_host(true);
        let app = launcher_router(host, None, None);
        let request = send(&app, "POST", "/api/library/windows/missing/close", None);
        let reply = async {
            let DesktopWindowOp::Close { reply, .. } = rx.recv().await.unwrap() else {
                panic!("close op expected")
            };
            reply
                .send(Err("desktop refused this close".into()))
                .unwrap();
        };
        let (response, ()) = tokio::join!(request, reply);
        assert_refusal(response, StatusCode::CONFLICT, "desktop refused this close").await;
    }

    #[tokio::test]
    async fn window_close_missing() {
        let (_dir, host, mut rx) = bridge_host(true);
        let app = launcher_router(host, None, None);
        let request = send(&app, "POST", "/api/library/windows/missing/close", None);
        let reply = async {
            let DesktopWindowOp::Close { reply, .. } = rx.recv().await.unwrap() else {
                panic!("close op expected")
            };
            reply.send(Ok(false)).unwrap();
        };
        let (response, ()) = tokio::join!(request, reply);
        assert_refusal(response, StatusCode::NOT_FOUND, "window not found").await;
    }

    #[tokio::test]
    async fn window_close_registry() {
        let (_dir, host, mut rx) = bridge_host(false);
        let app = launcher_router(host, None, None);
        let request = send(&app, "POST", "/api/library/windows/missing/close", None);
        let reply = async {
            let DesktopWindowOp::Close { reply, .. } = rx.recv().await.unwrap() else {
                panic!("close op expected")
            };
            reply.send(Ok(false)).unwrap();
        };
        let (response, ()) = tokio::join!(request, reply);
        assert_refusal(
            response,
            StatusCode::INTERNAL_SERVER_ERROR,
            "config: window registry not installed",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_toggle_on() {
        let (_dir, host, mut rx) = bridge_host(false);
        let app = launcher_router(host, None, None);
        let request = send(
            &app,
            "POST",
            "/api/library/devservers/probe/workspaces/on",
            Some(serde_json::json!({"prefix":"workspace"})),
        );
        let reply = async {
            let DesktopWindowOp::SetDevserverWorkspaceOn { reply, .. } = rx.recv().await.unwrap()
            else {
                panic!("SetDevserverWorkspaceOn op expected")
            };
            reply
                .send(Err("desktop refused this request".into()))
                .unwrap();
        };
        let (response, ()) = tokio::join!(request, reply);
        assert_refusal(
            response,
            StatusCode::CONFLICT,
            "desktop refused this request",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_toggle_off() {
        let (_dir, host, mut rx) = bridge_host(false);
        let app = launcher_router(host, None, None);
        let request = send(
            &app,
            "POST",
            "/api/library/devservers/probe/workspaces/off",
            Some(serde_json::json!({"prefix":"workspace"})),
        );
        let reply = async {
            let DesktopWindowOp::SetDevserverWorkspaceOn { reply, .. } = rx.recv().await.unwrap()
            else {
                panic!("SetDevserverWorkspaceOn op expected")
            };
            reply
                .send(Err("desktop refused this request".into()))
                .unwrap();
        };
        let (response, ()) = tokio::join!(request, reply);
        assert_refusal(
            response,
            StatusCode::CONFLICT,
            "desktop refused this request",
        )
        .await;
    }

    #[tokio::test]
    async fn devserver_forget_refused() {
        let (_dir, host, mut rx) = bridge_host(false);
        let app = launcher_router(host, None, None);
        let request = send(
            &app,
            "POST",
            "/api/library/devservers/probe/workspaces/forget",
            Some(serde_json::json!({"prefix":"workspace"})),
        );
        let reply = async {
            let DesktopWindowOp::ForgetDevserverWorkspace { reply, .. } = rx.recv().await.unwrap()
            else {
                panic!("ForgetDevserverWorkspace op expected")
            };
            reply
                .send(Err("desktop refused this request".into()))
                .unwrap();
        };
        let (response, ()) = tokio::join!(request, reply);
        assert_refusal(
            response,
            StatusCode::CONFLICT,
            "desktop refused this request",
        )
        .await;
    }

    #[tokio::test]
    async fn folder_picker_refused() {
        let (_dir, host, mut rx) = bridge_host(false);
        let app = launcher_router(host, None, None);
        let request = send(&app, "POST", "/api/library/fs/pick-folder", None);
        let reply = async {
            let DesktopWindowOp::PickFolder { reply, .. } = rx.recv().await.unwrap() else {
                panic!("PickFolder op expected")
            };
            reply
                .send(Err("desktop refused this request".into()))
                .unwrap();
        };
        let (response, ()) = tokio::join!(request, reply);
        assert_refusal(
            response,
            StatusCode::CONFLICT,
            "desktop refused this request",
        )
        .await;
    }

    #[tokio::test]
    async fn launcher_bearer() {
        let (_dir, host) = host();
        let app = launcher_router(
            host,
            Some(Arc::new(RwLock::new("launcher-secret".into()))),
            None,
        );
        assert_refusal(
            send(&app, "GET", "/api/library/windows", None).await,
            StatusCode::UNAUTHORIZED,
            "missing or invalid launcher bearer token",
        )
        .await;
    }

    #[tokio::test]
    async fn surface_bearer() {
        let (_dir, host) = host();
        let app = launcher_router(
            host,
            Some(Arc::new(RwLock::new("launcher-secret".into()))),
            None,
        );
        assert_refusal(
            send(&app, "GET", "/api/library/local-color", None).await,
            StatusCode::UNAUTHORIZED,
            "missing or invalid surface bearer token",
        )
        .await;
    }

    #[tokio::test]
    async fn owner_app() {
        use crate::route_authority::test_support::Caller;
        let (_dir, host) = host();
        let app = launcher_router(host, None, None);
        for caller in [Caller::Grantee, Caller::BrowserOwner] {
            for path in [
                "/api/library/tunnel/control",
                "/api/library/tunnel/conn?tunnel=x&conn=x",
                "/api/library/tunnel/state?tunnel=x",
            ] {
                let request = caller
                    .stamp(Request::get(path), None)
                    .body(Body::empty())
                    .unwrap();
                assert_refusal(
                    app.clone().oneshot(request).await.unwrap(),
                    StatusCode::FORBIDDEN,
                    "reverse tunnels are not available for this gateway role",
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn window_bridge_absent() {
        let (_dir, host) = host();
        let app = launcher_router(host, None, None);
        assert_refusal(
            send(&app, "POST", "/api/library/windows/missing/open", None).await,
            StatusCode::CONFLICT,
            crate::NO_DESKTOP,
        )
        .await;
    }

    #[tokio::test]
    async fn window_bridge_closed() {
        bridge_failure("closed").await;
    }
    #[tokio::test]
    async fn window_bridge_dropped_reply() {
        bridge_failure("dropped").await;
    }
    #[tokio::test]
    async fn window_bridge_refused() {
        bridge_failure("refused").await;
    }

    async fn bridge_failure(kind: &str) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open_at(dir.path().join("config.toml")).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let bridge = crate::DesktopBridge {
            window_ops: Some(tx),
            window_titles: Default::default(),
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            lib,
            bridge,
            crate::route_builder(),
        ));
        let app = launcher_router(host, None, None);
        let request = send(&app, "POST", "/api/library/windows/missing/open", None);
        let (response, message) = if kind == "closed" {
            drop(rx);
            (request.await, "desktop window manager unavailable")
        } else {
            let reply = async {
                let op = rx.recv().await.unwrap();
                let DesktopWindowOp::Open { reply, .. } = op else {
                    panic!("open op expected")
                };
                if kind == "dropped" {
                    drop(reply);
                } else {
                    reply
                        .send(Err("desktop policy refused this window".into()))
                        .unwrap();
                }
            };
            let (response, ()) = tokio::join!(request, reply);
            (
                response,
                if kind == "dropped" {
                    "desktop window manager dropped the request"
                } else {
                    "desktop policy refused this window"
                },
            )
        };
        assert_refusal(response, StatusCode::CONFLICT, message).await;
    }

    #[tokio::test]
    async fn workspace_mutation_read_only() {
        let (_dir, host) = host();
        let app = launcher_router(host, None, None);
        assert_refusal(send(&app, "POST", "/api/library/workspaces", Some(serde_json::json!({"path":"unused"}))).await, StatusCode::FORBIDDEN, "workspace mutation is available only on the desktop loopback; manage a devserver's workspaces from the desktop app or the CLI").await;
    }

    #[tokio::test]
    async fn workspace_mutation_not_ready() {
        let (_dir, host) = host();
        let app = launcher_router(host, None, Some(Arc::new(OnceLock::new())));
        assert_refusal(
            send(
                &app,
                "POST",
                "/api/library/workspaces",
                Some(serde_json::json!({"path":"unused"})),
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE,
            "launcher not ready",
        )
        .await;
    }
}

#[cfg(test)]
mod window_feed_gate_tests {
    //! The window feed beside a surface that stops: a set assembled after the
    //! surface's stop is never sent, a request for the feed is refused from
    //! the stop on, and a surface that is not stopping publishes as before.
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use chan_library::windows::WindowRegistry;
    use chan_workspace::Library;
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite;

    use super::{admitting_launcher_router, window_feed_probe, WindowFeedGate};
    use crate::{WindowKind, WindowSet, WorkspaceHost};

    const BOUND: Duration = Duration::from_secs(30);

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// What a client of the feed reads next: how many windows a set holds,
    /// or the end of its stream.
    #[derive(Debug, PartialEq, Eq)]
    enum Next {
        Set(usize),
        Ended,
    }

    async fn next(client: &mut Client) -> Next {
        tokio::time::timeout(BOUND, async {
            loop {
                match client.next().await {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        let set: WindowSet = serde_json::from_str(&text).expect("a window set");
                        return Next::Set(set.windows.len());
                    }
                    Some(Ok(tungstenite::Message::Close(_))) | Some(Err(_)) | None => {
                        return Next::Ended
                    }
                    Some(Ok(_)) => {}
                }
            }
        })
        .await
        .expect("the feed neither sent a set nor ended")
    }

    /// A launcher on a real listener whose feed gate refuses while
    /// `refusing` is set, with one window in its library.
    struct Served {
        host: Arc<WorkspaceHost>,
        refusing: Arc<AtomicBool>,
        address: SocketAddr,
        server: tokio::task::JoinHandle<()>,
        _home: tempfile::TempDir,
    }

    impl Served {
        async fn start() -> Self {
            let home = tempfile::tempdir().unwrap();
            let library = Library::open_at(home.path().join("config.toml")).unwrap();
            let host = Arc::new(WorkspaceHost::new(library, crate::route_builder()));
            host.install_window_registry(
                Arc::new(WindowRegistry::open(home.path().join("windows.json"))),
                "lib-test".into(),
            );
            host.mint_window(WindowKind::Terminal, None)
                .expect("mint a window");
            let refusing = Arc::new(AtomicBool::new(false));
            let gate = Self::gate_reading(&refusing);
            let app = admitting_launcher_router(host.clone(), None, None, None, None, Some(gate));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Served {
                host,
                refusing,
                address,
                server,
                _home: home,
            }
        }

        /// A gate that refuses while `refusing` is set.
        fn gate_reading(refusing: &Arc<AtomicBool>) -> WindowFeedGate {
            let read = Arc::clone(refusing);
            Arc::new(move || {
                if read.load(Ordering::SeqCst) {
                    return Err(super::WindowFeedRefusal::Stopping);
                }
                Ok(())
            })
        }

        /// Another gate over this surface's switch.
        fn gate(&self) -> WindowFeedGate {
            Self::gate_reading(&self.refusing)
        }

        fn feed_url(&self) -> String {
            format!("ws://{}/api/library/windows/watch", self.address)
        }

        /// A client of the feed that has read the first set.
        async fn client(&self) -> Client {
            let (mut client, _) = tokio_tungstenite::connect_async(self.feed_url())
                .await
                .expect("attach the feed");
            assert_eq!(
                next(&mut client).await,
                Next::Set(1),
                "fixture: the first set"
            );
            client
        }
    }

    /// A set assembled after the surface's stop is not sent, wherever in the
    /// feed's turn the stop lands. Here it lands between the turn's wake and
    /// its assembly, where a check made at the top of the turn has passed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_set_assembled_after_the_stop_is_not_sent() {
        let served = Served::start().await;
        let mut client = served.client().await;
        let stopping = Arc::clone(&served.refusing);
        window_feed_probe::before_next_assembly(&served.host, move || {
            stopping.store(true, Ordering::SeqCst)
        });

        served.host.library_change_notify().notify_waiters();

        assert_eq!(
            next(&mut client).await,
            Next::Ended,
            "a set assembled after the surface's stop was sent"
        );
        served.server.abort();
    }

    /// A surface that is not stopping publishes each change as before, with
    /// a gate installed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_surface_that_is_not_stopping_publishes_each_change() {
        let served = Served::start().await;
        let mut client = served.client().await;

        served
            .host
            .mint_window(WindowKind::Terminal, None)
            .expect("mint a second window");

        // The mint signals the change more than once, so a set of one window
        // can still be on its way.
        let mut published = next(&mut client).await;
        while published == Next::Set(1) {
            published = next(&mut client).await;
        }
        assert_eq!(
            published,
            Next::Set(2),
            "a change was not published beside an open gate"
        );
        served.server.abort();
    }

    /// The window list of a surface that has begun to stop answers 503, and
    /// the list of one that has not answers its set. The stop is read after
    /// the set is assembled: one that lands at the head of the request,
    /// where a check made first has passed, refuses it all the same.
    #[tokio::test]
    async fn a_window_list_assembled_after_the_stop_is_refused() {
        use tower::ServiceExt;
        let served = Served::start().await;
        let app = admitting_launcher_router(
            served.host.clone(),
            None,
            None,
            None,
            None,
            Some(served.gate()),
        );
        let list = || {
            axum::http::Request::builder()
                .uri("/api/library/windows")
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let open = app.clone().oneshot(list()).await.unwrap();
        assert_eq!(
            open.status().as_u16(),
            200,
            "a surface that is not stopping refused its window list"
        );

        let stopping = Arc::clone(&served.refusing);
        window_feed_probe::before_next_assembly(&served.host, move || {
            stopping.store(true, Ordering::SeqCst)
        });
        let refused = app.oneshot(list()).await.unwrap();

        assert_eq!(
            refused.status().as_u16(),
            503,
            "a window list assembled after the surface's stop was answered"
        );
        served.server.abort();
    }

    /// A window list assembled while the surface refused is not answered,
    /// although the surface stops refusing before the answer: the gate is
    /// read before the assembly too, and a refusal read there stands. Here
    /// the gate opens between the assembly and the read that follows it.
    #[tokio::test]
    async fn a_window_list_assembled_while_refused_is_not_answered_once_the_gate_opens() {
        use tower::ServiceExt;
        let served = Served::start().await;
        let app = admitting_launcher_router(
            served.host.clone(),
            None,
            None,
            None,
            None,
            Some(served.gate()),
        );
        served.refusing.store(true, Ordering::SeqCst);
        let opening = Arc::clone(&served.refusing);
        window_feed_probe::after_next_assembly(&served.host, move || {
            opening.store(false, Ordering::SeqCst)
        });

        let answered = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/library/windows")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            answered.status().as_u16(),
            503,
            "a window list assembled while its surface refused was answered once the surface \
             stopped refusing"
        );
        assert!(
            window_feed_probe::take_back(&served.host),
            "a refused window list was assembled all the same"
        );
        served.server.abort();
    }

    /// A feed turn that began while the surface refused sends no set,
    /// although the surface stops refusing before the turn's send: the
    /// stream ends. Here the gate opens between the turn's assembly and the
    /// read that follows it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_set_assembled_while_refused_is_not_sent_once_the_gate_opens() {
        let served = Served::start().await;
        let mut client = served.client().await;
        served.refusing.store(true, Ordering::SeqCst);
        let opening = Arc::clone(&served.refusing);
        window_feed_probe::after_next_assembly(&served.host, move || {
            opening.store(false, Ordering::SeqCst)
        });

        served.host.library_change_notify().notify_waiters();

        assert_eq!(
            next(&mut client).await,
            Next::Ended,
            "a set assembled while its surface refused was sent once the surface stopped \
             refusing"
        );
        assert!(
            window_feed_probe::take_back(&served.host),
            "a refused feed turn assembled its set all the same"
        );
        served.server.abort();
    }

    /// A request for the feed of a surface that has begun to stop is
    /// answered 503, and nothing is upgraded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_feed_request_to_a_stopping_surface_is_refused() {
        let served = Served::start().await;
        served.refusing.store(true, Ordering::SeqCst);

        let answered = tokio_tungstenite::connect_async(served.feed_url())
            .await
            .map(|_| "an upgrade");

        match answered {
            Err(tungstenite::Error::Http(response)) => assert_eq!(
                response.status().as_u16(),
                503,
                "a stopping surface refused its feed's request with another status"
            ),
            Ok(upgraded) => panic!("a stopping surface answered its feed's request {upgraded}"),
            Err(error) => panic!("a stopping surface answered its feed's request {error}"),
        }
        served.server.abort();
    }
}

#[cfg(test)]
mod window_feed_ping_tests {
    //! The window feed's answer to a client's ping: a `pong` on the same
    //! socket, with the feed's window sets the same in content and order as
    //! with no ping, and no pong for any other client frame.
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use chan_library::windows::WindowRegistry;
    use chan_workspace::Library;
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite;

    use super::launcher_router;
    use crate::{WindowKind, WindowSet, WorkspaceHost};

    const BOUND: Duration = Duration::from_secs(30);

    const PING: &str = r#"{"type":"ping"}"#;

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// One text frame a client of the feed reads, or the end of its stream.
    #[derive(Debug, PartialEq, Eq)]
    enum Frame {
        Set(WindowSet),
        Pong,
        Ended,
    }

    /// The next text frame the feed sends. The transport's own frames (the
    /// WebSocket Pong that answers a WebSocket Ping) are skipped.
    async fn next_frame(client: &mut Client) -> Frame {
        tokio::time::timeout(BOUND, async {
            loop {
                match client.next().await {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        if text.as_str() == r#"{"type":"pong"}"# {
                            return Frame::Pong;
                        }
                        let set = serde_json::from_str(&text).unwrap_or_else(|error| {
                            panic!("neither a set nor a pong: {text} ({error})")
                        });
                        return Frame::Set(set);
                    }
                    Some(Ok(tungstenite::Message::Close(_))) | Some(Err(_)) | None => {
                        return Frame::Ended
                    }
                    Some(Ok(_)) => {}
                }
            }
        })
        .await
        .expect("the feed neither sent a frame nor ended")
    }

    /// A host with one window in its library, built on a thread with no
    /// runtime. The window registry bridges its changes to the feed only on
    /// a runtime, so here no change reaches the feed but the ones a test
    /// signals, and every frame a test reads follows from what it sent.
    fn quiet_host(home: &Path) -> Arc<WorkspaceHost> {
        let home = home.to_path_buf();
        std::thread::spawn(move || {
            let library = Library::open_at(home.join("config.toml")).unwrap();
            let host = Arc::new(WorkspaceHost::new(library, crate::route_builder()));
            host.install_window_registry(
                Arc::new(WindowRegistry::open(home.join("windows.json"))),
                "lib-test".into(),
            );
            host.mint_window(WindowKind::Terminal, None)
                .expect("mint a window");
            host
        })
        .join()
        .expect("build the host")
    }

    /// Serve `host`'s launcher on a real listener and attach a client to its
    /// window feed, which has read the feed's first set.
    async fn attach(host: &Arc<WorkspaceHost>) -> (Client, WindowSet, tokio::task::JoinHandle<()>) {
        attach_to(launcher_router(host.clone(), None, None)).await
    }

    /// Serve `app` on a real listener and attach a client to its window
    /// feed, which has read the feed's first set.
    async fn attach_to(app: axum::Router) -> (Client, WindowSet, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/api/library/windows/watch"))
                .await
                .expect("attach the feed");
        let Frame::Set(first) = next_frame(&mut client).await else {
            panic!("fixture: the feed's first frame is not a set");
        };
        assert_eq!(first.windows.len(), 1, "fixture: the first set");
        (client, first, server)
    }

    /// A ping is answered with a pong and sends no set: two pings in a row
    /// draw two pongs in a row, and the set a change sends after them is
    /// the one the feed sent first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_feed_answers_a_ping_with_a_pong_and_no_set() {
        let home = tempfile::tempdir().unwrap();
        let host = quiet_host(home.path());
        let (mut client, first, server) = attach(&host).await;

        for _ in 0..2 {
            client
                .send(tungstenite::Message::text(PING))
                .await
                .expect("send a ping");
        }

        assert_eq!(
            next_frame(&mut client).await,
            Frame::Pong,
            "the feed did not answer a ping with a pong"
        );
        assert_eq!(
            next_frame(&mut client).await,
            Frame::Pong,
            "the feed sent a frame between the pongs of two pings in a row"
        );
        host.library_change_notify().notify_waiters();
        assert_eq!(
            next_frame(&mut client).await,
            Frame::Set(first),
            "the set the feed sent after a change is not the one it sent first"
        );
        server.abort();
    }

    /// No other client frame draws a pong: a frame the tenant's event
    /// socket reads (`sub`), a client's `pong`, `PING` in capitals, text
    /// that is not JSON, a binary frame holding a ping and a WebSocket Ping.
    /// The feed sends its set again after each, as after a change, so the
    /// frames before the pong of a ping sent last are one set per frame,
    /// each the set it sent first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_feed_answers_no_other_client_frame() {
        let home = tempfile::tempdir().unwrap();
        let host = quiet_host(home.path());
        let (mut client, first, server) = attach(&host).await;
        let others = [
            tungstenite::Message::text(r#"{"type":"sub","dir":""}"#),
            tungstenite::Message::text(r#"{"type":"pong"}"#),
            tungstenite::Message::text(r#"{"type":"PING"}"#),
            tungstenite::Message::text("ping"),
            tungstenite::Message::binary(PING.as_bytes().to_vec()),
            tungstenite::Message::Ping(Vec::new().into()),
        ];
        let sent = others.len();

        for frame in others {
            client.send(frame).await.expect("send a client frame");
        }
        client
            .send(tungstenite::Message::text(PING))
            .await
            .expect("send a ping");

        for each in 0..sent {
            assert_eq!(
                next_frame(&mut client).await,
                Frame::Set(first.clone()),
                "frame {each} after the client's frames is not the set the feed sent first"
            );
        }
        assert_eq!(
            next_frame(&mut client).await,
            Frame::Pong,
            "the frame after the sets is not the ping's pong"
        );
        host.library_change_notify().notify_waiters();
        assert_eq!(
            next_frame(&mut client).await,
            Frame::Set(first),
            "the feed sent a frame between the ping's pong and the set of a change"
        );
        server.abort();
    }

    /// A ping read once the surface has begun to stop draws no pong: the
    /// feed publishes nothing from the stop on, and its socket ends. The
    /// host signals no change, so the ping's arm is the only one that reads
    /// the stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_ping_to_a_stopping_surface_ends_the_feed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let home = tempfile::tempdir().unwrap();
        let host = quiet_host(home.path());
        let stopping = Arc::new(AtomicBool::new(false));
        let read = Arc::clone(&stopping);
        let gate: super::WindowFeedGate = Arc::new(move || {
            if read.load(Ordering::SeqCst) {
                return Err(super::WindowFeedRefusal::Stopping);
            }
            Ok(())
        });
        let app =
            super::admitting_launcher_router(host.clone(), None, None, None, None, Some(gate));
        let (mut client, _first, server) = attach_to(app).await;
        client
            .send(tungstenite::Message::text(PING))
            .await
            .expect("send a ping");
        assert_eq!(
            next_frame(&mut client).await,
            Frame::Pong,
            "fixture: a surface that is not stopping did not answer a ping"
        );

        stopping.store(true, Ordering::SeqCst);
        client
            .send(tungstenite::Message::text(PING))
            .await
            .expect("send a ping");

        assert_eq!(
            next_frame(&mut client).await,
            Frame::Ended,
            "a stopping surface answered a ping on its feed"
        );
        server.abort();
    }
}

#[cfg(test)]
mod phone_launcher_policy_tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex, OnceLock};

    use axum::body::Body;
    use axum::http::{header, HeaderValue, Request, StatusCode};
    use chan_workspace::Library;
    use tower::ServiceExt;

    use super::installed_phone_launcher_router;
    use crate::{
        DesktopBridge, DesktopWindowOp, DevserverFeedSource, LauncherWorkspace, LocalColorStore,
        LocalThemeStore, WindowKind, WindowOrigin, WindowRecord, WorkspaceHost,
    };

    struct RemoteWindowFeed(WindowRecord);

    impl DevserverFeedSource for RemoteWindowFeed {
        fn tmux_connections(&self) -> Vec<chan_library::windows::TmuxConnectionRecord> {
            Vec::new()
        }

        fn windows(&self) -> Vec<WindowRecord> {
            vec![self.0.clone()]
        }

        fn workspaces(&self) -> Vec<LauncherWorkspace> {
            Vec::new()
        }

        fn pane_color(&self, _library_id: &str) -> Option<String> {
            None
        }
    }

    #[derive(Default)]
    struct StyleStore {
        color: Mutex<Option<String>>,
        theme: Mutex<Option<String>>,
    }

    impl LocalColorStore for StyleStore {
        fn get(&self) -> Option<String> {
            self.color.lock().unwrap().clone()
        }

        fn set(&self, color: Option<String>) -> Result<(), String> {
            *self.color.lock().unwrap() = color;
            Ok(())
        }
    }

    impl LocalThemeStore for StyleStore {
        fn get(&self) -> Option<String> {
            self.theme.lock().unwrap().clone()
        }

        fn set(&self, theme: Option<String>) -> Result<(), String> {
            *self.theme.lock().unwrap() = theme;
            Ok(())
        }
    }

    #[tokio::test]
    async fn phone_launcher_keeps_appearance_controls() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open_at(dir.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(library, crate::phone_route_builder()));
        let store = Arc::new(StyleStore::default());
        host.install_local_color_store(store.clone());
        host.install_local_theme_store(store);
        let cell = Arc::new(OnceLock::new());
        cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap())
            .unwrap();
        let router = installed_phone_launcher_router(
            &host,
            None,
            Arc::clone(&cell),
            Arc::new([7u8; 32]),
            Arc::new(std::sync::RwLock::new(cell.get().copied())),
        );
        for (path, body, field, expected) in [
            (
                "/api/library/local-color",
                r##"{"color":"#123456"}"##,
                "color",
                "#123456",
            ),
            (
                "/api/library/local-theme",
                r#"{"theme":"dark"}"#,
                "theme",
                "dark",
            ),
        ] {
            let req = Request::builder()
                .method("PUT")
                .uri(path)
                .header("Content-Type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = router.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{path}");
            let req = Request::builder().uri(path).body(Body::empty()).unwrap();
            let response = router.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value[field], expected);
        }
    }

    #[tokio::test]
    async fn phone_tenant_paths_do_not_reach_launcher_fallback() {
        let router =
            super::phone_tenant_gate(axum::Router::new().fallback(|| async { StatusCode::OK }));
        for path in [
            "/terminal",
            "/workspace-a/api/fs/file",
            "/notes-deadbeef",
            "/notes-deadbeef/api/fs/file",
            "/other/api/fs/file",
            "/control-a/api/terminals",
        ] {
            let req = Request::builder().uri(path).body(Body::empty()).unwrap();
            let response = router.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
        let req = Request::builder()
            .uri("/settings")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn phone_launcher_fallback_does_not_cache_responses() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open_at(dir.path().join("config.toml")).unwrap();
        let host = Arc::new(WorkspaceHost::new(library, crate::phone_route_builder()));
        let cell = Arc::new(OnceLock::new());
        cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap())
            .unwrap();
        let phone = installed_phone_launcher_router(
            &host,
            None,
            Arc::clone(&cell),
            Arc::new([7u8; 32]),
            Arc::new(std::sync::RwLock::new(cell.get().copied())),
        );
        let request = Request::builder()
            .uri("/api/not-a-route")
            .body(Body::empty())
            .unwrap();
        let response = phone.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
    }

    #[tokio::test]
    async fn phone_launcher_preserves_remote_window_bridge_actions() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open_at(dir.path().join("config.toml")).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let bridge = DesktopBridge {
            window_ops: Some(tx),
            ..DesktopBridge::default()
        };
        let host = Arc::new(WorkspaceHost::with_desktop_bridge(
            library,
            bridge,
            crate::phone_route_builder(),
        ));
        host.install_devserver_feed(Arc::new(RemoteWindowFeed(WindowRecord {
            window_id: "remote".into(),
            library_id: "lib-remote".into(),
            kind: WindowKind::Terminal,
            title: "Remote".into(),
            ordinal: 1,
            label: String::new(),
            workspace_path: None,
            prefix: "/terminal".into(),
            token: "remote-token".into(),
            persisted: true,
            connected: true,
            holders: None,
            active_transfer: false,
            control: false,
            tmux: None,
            hidden: false,
            origin: WindowOrigin::Native,
            start_terminal: false,
            native_terminal: None,
        })));
        let cell = Arc::new(OnceLock::new());
        cell.set("127.0.0.1:8080".parse::<SocketAddr>().unwrap())
            .unwrap();
        let router = installed_phone_launcher_router(
            &host,
            None,
            Arc::clone(&cell),
            Arc::new([7u8; 32]),
            Arc::new(std::sync::RwLock::new(cell.get().copied())),
        );
        let label_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let label_calls_for_bridge = Arc::clone(&label_calls);
        tokio::spawn(async move {
            while let Some(op) = rx.recv().await {
                match op {
                    DesktopWindowOp::Open { reply, .. }
                    | DesktopWindowOp::Hide { reply, .. }
                    | DesktopWindowOp::ConnectDevserver { reply, .. }
                    | DesktopWindowOp::DisconnectDevserver { reply, .. }
                    | DesktopWindowOp::ConnectGateway { reply, .. }
                    | DesktopWindowOp::DisconnectGateway { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                    DesktopWindowOp::Close { reply, .. } => {
                        let _ = reply.send(Ok(true));
                    }
                    DesktopWindowOp::SetWindowLabel { id, label, reply } => {
                        assert_eq!(id, "remote");
                        assert_eq!(label, "Caption");
                        label_calls_for_bridge.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let _ = reply.send(Ok(()));
                    }
                    _ => panic!("unexpected bridge request"),
                }
            }
        });
        for path in [
            "/api/library/windows/remote/open",
            "/api/library/windows/remote/hide",
            "/api/library/windows/remote/close",
            "/api/library/devservers/remote/connect",
            "/api/library/devservers/remote/disconnect",
            "/api/library/gateways/remote/connect",
            "/api/library/gateways/remote/disconnect",
        ] {
            let req = Request::builder()
                .method("POST")
                .uri(path)
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{path}");
        }
        let req = Request::builder()
            .method("GET")
            .uri("/api/library/windows")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let req = Request::builder()
            .method("PUT")
            .uri("/api/library/windows/remote/label")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"label":"Caption"}"#))
            .unwrap();
        let response = router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(label_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        let req = Request::builder()
            .method("DELETE")
            .uri("/api/library/windows/remote")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
