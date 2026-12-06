//! Desktop-only config.
//!
//! The chan registry (`~/.chan/config.toml`) is the source of truth
//! for which workspaces exist. This file holds only desktop-specific
//! state that has no place in chan proper; [`Config`]'s field docs list
//! it.
//!
//! Per-workspace serve URLs are intentionally NOT persisted: chan rotates
//! the bearer token on every `chan serve`, so a saved URL would
//! decay to garbage between launches. The URL lives in `AppState`
//! in memory while a serve is running, and the desktop webview
//! reloads it fresh on every On toggle.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chan_server::{
    DevserverEntry, DevserverInput, DevserverRegistry, DevserverStatus, GatewayEntry, GatewayInput,
    GatewayRegistry, WireguardKeyOutcome,
};
use serde::{Deserialize, Serialize};

use crate::devserver::DevserverConns;

/// Cap on how many window geometry records we retain in the LRU stack.
pub const MAX_WINDOW_GEOMETRY_RECORDS: usize = 20;

/// Cap on how many distinct monitor signatures we remember per window in the
/// geometry LRU. Five covers a laptop that docks / undocks across a couple of
/// external-monitor layouts and flips back without losing any layout's stored
/// size + position. Newest signature first; older ones evicted past the cap.
pub const MAX_WINDOW_GEOMETRIES: usize = 5;

/// A devserver the desktop dials out to: a headless `chan devserver`
/// running on some box (often reached over an `ssh -L` local forward).
/// A devserver is a multi-workspace aggregator: the desktop groups its
/// workspaces under one `[DEVSERVER {host}]` launcher section and drives
/// them through the devserver's management API.
///
/// This struct is the *local* connection recipe only: the full devserver URL
/// (scheme included) the desktop dials plus the user's connect `script` (the
/// control terminal runs it, e.g. an `ssh -L` invocation). The devserver owns
/// the per-workspace URLs/tokens and their lifecycle; the desktop persists
/// just enough to re-offer the connection and re-open its windows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Devserver {
    /// Stable desktop-local identifier used for row actions, window
    /// restore, and the in-memory connection-state map. Not sent to the
    /// devserver.
    pub id: String,
    /// The full devserver URL the desktop dials, scheme included
    /// (`https://box.example.com:8787`, or `http://127.0.0.1:8787` for an
    /// `ssh -L` loopback forward). The scheme is load-bearing: the dial path
    /// branches raw-tunnel vs proxied-HTTPS on it. The parsed host is also the
    /// default
    /// `[DEVSERVER {host}]` section label until the devserver reports its own
    /// `host_label`. A missing port defaults from the scheme at dial time.
    pub url: String,
    /// The connect script the CONTROL TERMINAL runs in its PTY (typically
    /// an `ssh user@box -L {port}:localhost:{port} chan devserver ...`).
    /// It blocks for the life of the session; its return means the
    /// session ended (the CONTROL TERMINAL then offers re-run / disconnect).
    #[serde(default)]
    pub script: String,
    /// Optional user label for the launcher section header and window
    /// titles. Empty falls back to the URL host.
    #[serde(default)]
    pub label: String,
    /// Bearer token for the devserver. Write-only over the launcher wire: the
    /// registry reports its presence via `has_token` and never echoes the
    /// value back. Stored so a connect script can be just the transport setup
    /// (for example `ssh -N`) while the credential comes from the Address URL;
    /// empty means scrape/read a fresh token at dial.
    #[serde(default)]
    pub token: String,
    /// Wall-clock millis when the devserver was added.
    #[serde(default)]
    pub added_at: u64,
    /// Whether the control terminal auto-hides on a successful connect (the
    /// devserver form's "auto-hide control terminal on success" checkbox). The
    /// connect flow reads it to hide the control terminal programmatically (no
    /// bury notice) once connected.
    #[serde(default)]
    pub auto_hide_control: bool,
    /// Read-only markers found in config files written by the pick-one
    /// gateway flow: the picked devserver's OWNER username plus its full id.
    /// The startup migration converts such a row into a [`Gateway`] entry
    /// (and clears them on a row it keeps). Never written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_devserver_id: Option<String>,
}

/// Persisted consent for one shared devserver's exact gateway identity.
/// Labels, proxy origins, and short discriminators are intentionally absent:
/// authority is keyed by immutable owner UUID plus the full devserver id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeDevserverTrust {
    /// None only on legacy records. Legacy username-keyed trust is retained
    /// for readable config migration but never authorizes native IPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<uuid::Uuid>,
    pub owner: String,
    pub devserver_id: String,
}

/// A gateway the desktop holds an account-level connection to: the public
/// identity origin the user added on the launcher's Gateways screen. The
/// desktop signs in once per gateway account, polls the gateway's devserver
/// roster, and synthesizes the rostered devservers into the launcher list.
/// Only this connection recipe persists; roster rows are volatile and the
/// account PAT lives in the OS keyring (keyed by the identity origin), so a
/// removed-then-re-added gateway reconnects without a fresh sign-in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Gateway {
    /// Stable desktop-minted id (`gw-` + 8 lowercase hex). The hex segment
    /// (sans prefix) rides inside synthesized devserver row ids, whose
    /// charset is pinned to `[A-Za-z0-9_-]`.
    pub id: String,
    /// The gateway's public identity origin, scheme included, no path
    /// (`https://gw.chan.app`). Normalized to an origin at add time.
    pub url: String,
    /// Optional user label for the gateway badge; empty falls back to the
    /// URL host.
    #[serde(default)]
    pub label: String,
    /// Connect intent: enabled gateways auto-connect at startup. Connect
    /// persists `true`, disconnect persists `false`. Defaults `true` so a
    /// hand-added row behaves like a freshly added one.
    #[serde(default = "gateway_enabled_default")]
    pub enabled: bool,
    /// Wall-clock millis when the gateway was added (or when its legacy
    /// devserver row was converted).
    #[serde(default)]
    pub added_at: u64,
    /// Shared devservers the user has allowed to receive native IPC. Trust is
    /// scoped by this enclosing gateway row and survives disconnect/restart;
    /// removing the gateway removes the records with it.
    #[serde(default)]
    pub native_trust: Vec<NativeDevserverTrust>,
    /// A hand-written or unmigrated enrollment wg-quick file. It keeps
    /// its single-tunnel meaning; enrolled parameters use their key file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard: Option<PathBuf>,
    /// The public half of the WireGuard key generated for this gateway,
    /// base64 as `wg` prints it; the private half is in the row's key file
    /// under the desktop's `wireguard` directory and nowhere else. Absent
    /// until a key is generated, and left off the file then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_public_key: Option<String>,
    /// The key the gateway enrolled at the last sign-in that sent one. A
    /// generated key that differs, a replaced one among them, is not
    /// enrolled yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_enrolled_key: Option<String>,
    /// Host map accompanying an unmigrated enrollment file. Once migrated,
    /// each ingress carries its own map in `wireguard_enrollment`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wireguard_hosts: Vec<WireguardHost>,
    /// Enrolled tunnel parameters. The private key stays in its owner-only
    /// file; `wireguard` is reserved for a hand-written or unmigrated file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_enrollment: Option<WireguardEnrollment>,
    /// An obsolete owned client file whose removal follows a kept enrollment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireguard_cleanup: Option<WireguardCleanup>,
}

/// Byte ownership survives later changes to the enrolled key or parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardCleanup {
    pub path: PathBuf,
    pub sha256: String,
}

impl WireguardCleanup {
    fn new(path: PathBuf, bytes: &[u8]) -> Self {
        use sha2::Digest;
        Self {
            path,
            sha256: format!("{:x}", sha2::Sha256::digest(bytes)),
        }
    }
}

/// Shared client settings and each node's peer, without private material.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardEnrollment {
    pub key_file: PathBuf,
    pub addresses: Vec<String>,
    pub allowed_ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_keepalive: Option<u16>,
    pub ingresses: Vec<WireguardIngress>,
}

/// One name of a gateway's host map as the row stores it: an exact
/// lowercase DNS name, or `*.` and one, matching every label depth below it,
/// with the tunnel addresses it is reached at. The serde mirror of
/// chan-wireguard's `HostRoute`, which carries no serde of its own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardHost {
    pub name: String,
    pub addresses: Vec<std::net::IpAddr>,
}

/// One gateway node's WireGuard interface and the names it routes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireguardIngress {
    pub id: String,
    pub endpoint: String,
    pub public_key: String,
    pub hosts: Vec<WireguardHost>,
}

impl Gateway {
    /// The source identifying the current tunnel for adoption and status.
    pub fn wireguard_source(&self) -> Option<&Path> {
        self.wireguard_enrollment
            .as_ref()
            .map(|enrollment| enrollment.key_file.as_path())
            .or(self.wireguard.as_deref())
    }

    pub fn trusts_native(&self, owner_user_id: uuid::Uuid, devserver_id: &str) -> bool {
        self.native_trust.iter().any(|trust| {
            trust.owner_user_id == Some(owner_user_id) && trust.devserver_id == devserver_id
        })
    }

    /// The row's host map as the proxy routes it, passed at every adopt of
    /// the row's file.
    pub fn host_routes(&self) -> Vec<chan_wireguard::HostRoute> {
        self.wireguard_enrollment
            .as_ref()
            .and_then(|enrollment| enrollment.ingresses.first())
            .map(|ingress| &ingress.hosts)
            .unwrap_or(&self.wireguard_hosts)
            .iter()
            .map(|host| chan_wireguard::HostRoute {
                name: host.name.clone(),
                addresses: host.addresses.clone(),
            })
            .collect()
    }
}

/// Read one persisted shared-devserver trust decision. The gateway row is the
/// outer trust boundary, so an absent gateway is an error rather than an
/// untrusted answer that might hide a mid-flight removal.
pub fn native_trust(
    store: &Arc<Mutex<ConfigStore>>,
    gateway_id: &str,
    owner_user_id: uuid::Uuid,
    devserver_id: &str,
) -> Result<bool, String> {
    let cfg = store.lock().unwrap().get().map_err(|e| e.to_string())?;
    let gateway = cfg.gateway(gateway_id)?;
    Ok(gateway.trusts_native(owner_user_id, devserver_id))
}

/// Persist or remove one exact shared-devserver trust tuple. Returns whether
/// the file changed; repeated PUT/DELETE operations are idempotent.
pub fn set_native_trust(
    store: &Arc<Mutex<ConfigStore>>,
    gateway_id: &str,
    owner_user_id: uuid::Uuid,
    owner: &str,
    devserver_id: &str,
    trusted: bool,
) -> Result<bool, String> {
    let mut store = store.lock().unwrap();
    let mut cfg = store.get().map_err(|e| e.to_string())?;
    let gateway = cfg.gateway_mut(gateway_id)?;
    let present = gateway.trusts_native(owner_user_id, devserver_id);
    if present == trusted {
        return Ok(false);
    }
    if trusted {
        gateway.native_trust.push(NativeDevserverTrust {
            owner_user_id: Some(owner_user_id),
            owner: owner.to_string(),
            devserver_id: devserver_id.to_string(),
        });
    } else {
        gateway.native_trust.retain(|trust| {
            trust.owner_user_id != Some(owner_user_id) || trust.devserver_id != devserver_id
        });
    }
    store.save(&cfg).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Cleanup-only removal for a roster row that disappeared before its UUID can
/// be read from the new snapshot. This never grants authority.
pub fn prune_native_trust_by_label(
    store: &Arc<Mutex<ConfigStore>>,
    gateway_id: &str,
    owner: &str,
    devserver_id: &str,
) -> Result<bool, String> {
    let mut store = store.lock().unwrap();
    let mut cfg = store.get().map_err(|e| e.to_string())?;
    let gateway = cfg.gateway_mut(gateway_id)?;
    let before = gateway.native_trust.len();
    gateway
        .native_trust
        .retain(|trust| trust.owner != owner || trust.devserver_id != devserver_id);
    if gateway.native_trust.len() == before {
        return Ok(false);
    }
    store.save(&cfg).map_err(|e| e.to_string())?;
    Ok(true)
}

fn gateway_enabled_default() -> bool {
    true
}

/// The title bar tabs preference of a config without the field: on, so a fresh
/// install and an upgrade from a desktop that predates it both put a window's
/// tabs in its title bar where the host offers that (`titlebar_tabs.rs`).
fn titlebar_tabs_default() -> bool {
    true
}

/// Plain monitor descriptor, decoupled from Tauri so the geometry math stays
/// unit-testable without a window system (this module links no Tauri). `serve`
/// maps each `tauri::Monitor` to one of these: the full bounds + `scale` form
/// the monitor SIGNATURE; the `work_*` usable area drives the on-screen clamp.
/// Physical pixels throughout (OS desktop coordinates).
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorDesc {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub work_x: i32,
    pub work_y: i32,
    pub work_w: u32,
    pub work_h: u32,
    pub scale: f64,
}

/// The same descriptor in LOGICAL points: every physical bound divided by the
/// monitor's own scale. tao reports monitor bounds as points times that
/// monitor's scale, so mixed-scale monitors can OVERLAP in physical space;
/// dividing each back to points restores the single, non-overlapping global
/// points map that stored window geometry (also points) is identified and
/// clamped against.
pub fn to_points(m: &MonitorDesc) -> MonitorDesc {
    let s = if m.scale > 0.0 { m.scale } else { 1.0 };
    MonitorDesc {
        x: (m.x as f64 / s).round() as i32,
        y: (m.y as f64 / s).round() as i32,
        w: (m.w as f64 / s).round() as u32,
        h: (m.h as f64 / s).round() as u32,
        work_x: (m.work_x as f64 / s).round() as i32,
        work_y: (m.work_y as f64 / s).round() as i32,
        work_w: (m.work_w as f64 / s).round() as u32,
        work_h: (m.work_h as f64 / s).round() as u32,
        scale: m.scale,
    }
}

/// One captured OS window geometry, tagged with the monitor signature it was
/// captured under. LOGICAL points (the global AppKit window coordinate space):
/// points tile cleanly across mixed-DPI monitors and are scale-independent to
/// apply, so a restore lands at the right size and monitor even when the window
/// is rebuilt hidden on a different-scale display. `x,y` is the OUTER (top-left)
/// position; `w,h` the INNER (content) size, each converted from
/// `WebviewWindow::{outer_position, inner_size}` at capture via the window's
/// scale factor and re-applied as `LogicalPosition` / `LogicalSize` at build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WindowGeometry {
    /// Monitor signature at capture time (see [`monitor_signature`]). The
    /// geometry is only re-applied as a full restore when the live signature
    /// matches, so a stored `x,y` can't open a window off a desktop it no
    /// longer fits.
    pub monitor_sig: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    /// Wall-clock millis at capture; newest first within a record's
    /// per-signature LRU. Diagnostics + eviction order only.
    pub saved_at: u64,
}

/// Desktop-owned OS window geometry for one window, with a small
/// per-monitor-signature LRU so a machine that flips monitor layout and back
/// restores each layout's own size + position. Keyed by the stable native
/// window label. Geometry lives here for all window classes because only
/// chan-desktop can read and set OS window pixels.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowGeometryRecord {
    /// Native Tauri window label -- the join key. Watcher windows reopen at the
    /// same `{library_id}::{window_id}`.
    pub window_label: String,
    /// Per-signature geometry LRU, newest first, capped at
    /// [`MAX_WINDOW_GEOMETRIES`].
    #[serde(default)]
    pub geometries: Vec<WindowGeometry>,
    /// Wall-clock millis of the most recent capture for this window; newest
    /// record first in the stack. Diagnostics + LRU eviction.
    pub saved_at: u64,
}

/// Result of resolving a window's stored geometry against the CURRENT monitor
/// signature ([`lookup_window_geometry`]).
#[derive(Debug, Clone, PartialEq)]
pub enum GeometryMatch {
    /// Signature matched (same monitor hardware): high confidence -- restore the
    /// stored position + size.
    Exact(WindowGeometry),
    /// No signature match (monitor layout changed): lower confidence, but still
    /// restore the most-recent stored geometry. The apply path clamps it to the
    /// monitor the stored position falls on, preserving the position when it is
    /// on-screen rather than centering + shrinking on the primary.
    Fallback(WindowGeometry),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Privacy follows the viewing desktop across all connected libraries.
    #[serde(default)]
    pub privacy: crate::privacy::PrivacySettings,
    /// Client session name presented by native windows; empty keeps automatic naming.
    #[serde(default)]
    pub client_session_name: String,
    /// Preferred loopback port for the embedded local server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_port: Option<u16>,
    /// Configured devservers (multi-workspace aggregators the desktop
    /// dials out to). Each renders its own `[DEVSERVER {host}]` launcher
    /// section. The per-workspace URLs/tokens are NOT persisted (the
    /// devserver rotates them); only the connection recipe is.
    #[serde(default)]
    pub devservers: Vec<Devserver>,
    /// Configured gateways: account-level connections whose devserver
    /// rosters the desktop synthesizes into the launcher list. Only the
    /// connection recipe persists (see [`Gateway`]); the rostered rows are
    /// volatile. `#[serde(default)]`: configs predating gateways read empty,
    /// and a downgrade ignores the unknown field.
    #[serde(default)]
    pub gateways: Vec<Gateway>,
    /// Desktop-owned OS window geometry, one [`WindowGeometryRecord`] per window
    /// label, each with its own per-monitor-signature LRU. Geometry is keyed by
    /// the stable native label and covers every window class, since only
    /// the desktop can read / set OS window pixels. Newest record first; capped
    /// at `MAX_WINDOW_GEOMETRY_RECORDS` windows.
    #[serde(default)]
    pub window_geometry: Vec<WindowGeometryRecord>,
    /// The LOCAL library's pane-highlight colour (hex `#rrggbb`), or `None` for
    /// the default accent. Backs the [`LocalColorStore`](chan_server::LocalColorStore)
    /// the host reads when minting local windows (terminals + workspaces). The
    /// launcher's local-colour route writes it; the per-devserver colour lives on
    /// each [`Devserver`].
    #[serde(default)]
    pub local_color: Option<String>,
    /// The launcher's light/dark choice (`"dark"` / `"light"`), or `None` to
    /// follow the OS (the default, so shipping this changes nothing until the
    /// user first toggles). Backs the [`LocalThemeStore`](chan_server::LocalThemeStore)
    /// that local standalone terminal windows read + watch; the launcher's
    /// local-theme route writes it. Remote and devserver terminals are unaffected
    /// (their host installs no store).
    #[serde(default)]
    pub launcher_theme: Option<String>,
    /// Whether a window's page puts its tab bar in the title bar, on macOS and
    /// Windows (`titlebar_tabs.rs`). On by default, so a fresh install and a
    /// config that predates the field both put the tabs there and only a
    /// stored `false` keeps the normal title bar; Settings writes it, and it
    /// applies to every window the desktop builds, whatever tenant it shows.
    #[serde(default = "titlebar_tabs_default")]
    pub titlebar_tabs: bool,
}

/// A desktop without a `config.json` runs with the empty object's config, so a
/// missing file and a file that predates a field agree on every default by
/// construction.
impl Default for Config {
    fn default() -> Self {
        serde_json::from_str("{}").expect("an empty object deserializes as a Config")
    }
}

impl Config {
    /// The gateway row `id`, or the "no gateway" refusal every lookup gives.
    fn gateway(&self, id: &str) -> Result<&Gateway, String> {
        self.gateways
            .iter()
            .find(|gateway| gateway.id == id)
            .ok_or_else(|| format!("no gateway {id}"))
    }

    /// Mutable [`Self::gateway`].
    fn gateway_mut(&mut self, id: &str) -> Result<&mut Gateway, String> {
        self.gateways
            .iter_mut()
            .find(|gateway| gateway.id == id)
            .ok_or_else(|| format!("no gateway {id}"))
    }
}

pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            path: config_path()?,
        })
    }

    /// Test-only store at an explicit path; production stores resolve
    /// their path through [`ConfigStore::new`].
    #[cfg(test)]
    pub(crate) fn at_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// The directory of the gateways' WireGuard key and client files:
    /// `wireguard` beside this file, `<chan home>/desktop/wireguard`.
    pub fn wireguard_dir(&self) -> PathBuf {
        self.path.with_file_name("wireguard")
    }

    /// Durable store for unanswered devserver window hides:
    /// `pending-window-hides.json` beside this file.
    pub fn pending_window_hides_path(&self) -> PathBuf {
        self.path.with_file_name("pending-window-hides.json")
    }

    pub fn get(&self) -> io::Result<Config> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e),
        }
    }

    /// Store a chosen embedded port without replacing an existing preference.
    pub(crate) fn save_embedded_port_if_absent(&mut self, port: u16) -> io::Result<()> {
        let mut cfg = self.get()?;
        if cfg.embedded_port.is_none() || cfg.embedded_port == Some(0) {
            cfg.embedded_port = Some(port);
            self.save(&cfg)?;
        }
        Ok(())
    }

    /// This file holds devserver bearer tokens and token-bearing URLs, so it
    /// is written like the token stores it sits beside: through
    /// chan-workspace's atomic_write (tempfile + fsync of the file AND the
    /// parent dir + rename), then narrowed to 0600 on unix. A plain write and
    /// rename would leave the token at the process umask with no fsync behind
    /// the publication.
    ///
    /// atomic_write carries an existing file's mode across the rename, so the
    /// chmod runs on every save rather than only where the file is created:
    /// a config that reaches this process group- or world-readable does not
    /// stay that way.
    pub fn save(&mut self, cfg: &Config) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(cfg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        chan_workspace::fs_ops::atomic_write(&self.path, &bytes)
            .map_err(|e| io::Error::other(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

/// Side effect run after a devserver row is removed via the registry's
/// [`remove`](DevserverRegistry::remove) (the HTTP `DELETE` path), so that path
/// reaps a live connection/windows (the desktop's `teardown_devserver_connection`).
/// Set once, after the Tauri `AppHandle` exists (the registry installs before it),
/// via the shared [`OnceLock`] cell -- the chan-server-side registry can't see
/// the `AppHandle` directly, so the desktop injects the teardown as a closure.
/// The returned handle lets async gateway policy paths await teardown before a
/// reconnect; the synchronous registry-remove path explicitly detaches it.
/// A no-op when nothing is live (removing a not-connected devserver).
pub type DevserverRemoveHook =
    Arc<dyn Fn(&str) -> tauri::async_runtime::JoinHandle<()> + Send + Sync>;

/// chan-desktop's [`DevserverRegistry`] implementation -- the bridge the
/// launcher's `/api/library/devservers` routes reach through
/// [`WorkspaceHost::devserver_registry`](chan_server::WorkspaceHost::devserver_registry).
/// It wraps the SHARED [`ConfigStore`] handle (the same `Arc<Mutex<ConfigStore>>`
/// the desktop's own commands and window geometry use), so every config
/// write -- devserver CRUD and window state -- serializes
/// through one lock and can't lose an update to a concurrent full-file rewrite.
///
/// The token is write-only: `add`/`update` accept it, `list` and the returned
/// entry only report [`has_token`](DevserverEntry::has_token). A blank/absent
/// token on update keeps the stored one unless the caller sets `clear_token`.
pub struct DevserverConfigRegistry {
    store: Arc<Mutex<ConfigStore>>,
    /// Filled (once the `AppHandle` exists) with the live-connection teardown;
    /// `remove` fires it after dropping a row so the HTTP `DELETE` reaps the
    /// same connection/windows the Tauri command does. Empty until then (and on
    /// headless surfaces) -- `remove` then only drops the config row.
    on_remove: Arc<OnceLock<DevserverRemoveHook>>,
    /// The live connection map (shared with `AppState.devservers`), so `list`
    /// reports each row's [`DevserverEntry::status`] -- the launcher shows
    /// Connect vs Disconnect + gates Edit read-only off it.
    conns: Arc<DevserverConns>,
    /// Devservers with a connect request currently in flight. Shared with
    /// `AppState.devserver_connecting`, so list reports `connecting` during the
    /// coalesced dial attempt.
    connecting: Arc<Mutex<HashSet<String>>>,
    /// The connected-devserver feed (shared with `AppState.devserver_feed`), so
    /// `list` resolves each row's `library_id` from the live window snapshot.
    /// `WorkspaceHost::pane_color` matches a devserver window's `library_id`
    /// against these entries to find its colour, so the projection MUST carry it.
    feed: Arc<crate::DevserverFeed>,
    /// The gateway runtime map (shared with `AppState.gateway_manager`):
    /// `list` appends one synthesized row per rostered gateway devserver,
    /// so connected gateways' devservers appear beside the persisted rows.
    gateway_manager: Arc<crate::gateway::GatewayManager>,
    /// Shared pending window hides; permanent row removal clears any entries
    /// owned by the deleted devserver id.
    pending_hides: Option<Arc<crate::window_watcher::PendingHideState>>,
}

impl DevserverConfigRegistry {
    pub fn new(
        store: Arc<Mutex<ConfigStore>>,
        on_remove: Arc<OnceLock<DevserverRemoveHook>>,
        conns: Arc<DevserverConns>,
        connecting: Arc<Mutex<HashSet<String>>>,
        feed: Arc<crate::DevserverFeed>,
        gateway_manager: Arc<crate::gateway::GatewayManager>,
    ) -> Self {
        Self {
            store,
            on_remove,
            conns,
            connecting,
            feed,
            gateway_manager,
            pending_hides: None,
        }
    }

    pub(crate) fn with_pending_hides(
        mut self,
        pending_hides: Arc<crate::window_watcher::PendingHideState>,
    ) -> Self {
        self.pending_hides = Some(pending_hides);
        self
    }
}

/// Project a rostered gateway devserver into a launcher row. The id is the
/// synthesized `gw:` triple; connection state reads the same conns /
/// connecting / feed maps as persisted rows (keyed by that id); the roster
/// supplies label, liveness, and provenance. Synthesized rows carry no
/// local config: no token, no script, no editing.
fn entry_from_roster_row(
    gateway: &Gateway,
    row: &crate::gateway::RosterDevserver,
    conns: &DevserverConns,
    connecting: &Arc<Mutex<HashSet<String>>>,
    feed: &crate::DevserverFeed,
) -> DevserverEntry {
    let id = crate::gateway::synthesized_row_id(&gateway.id, &row.owner, &row.devserver_id);
    let (host, port) = url::Url::parse(&gateway.url)
        .ok()
        .and_then(|u| {
            let host = u.host_str()?.to_string();
            Some((host, u.port_or_known_default().unwrap_or(443)))
        })
        .unwrap_or_else(|| (gateway.url.clone(), 443));
    let (os, pretty_name) = feed.os_of(&id).unwrap_or_default();
    let connection_health = connection_health(&id, conns, feed);
    let rows_hidden = rows_hidden(&id, conns, feed);
    DevserverEntry {
        // Three-way mapping for rostered rows: a live conn reports
        // Connected (the window-feed watchdog still owns quiet-conn
        // Unreachable), an unconnected row follows the roster's online
        // bit - offline rows get the lost dot BEFORE any connect attempt.
        // Gateway-level trouble (the roster fetch failing) stays on the
        // GatewayEntry badge, never painted across rows.
        status: if conns.is_connected(&id) {
            if feed.is_unreachable(&id) {
                DevserverStatus::Unreachable
            } else {
                DevserverStatus::Connected
            }
        } else if connecting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
        {
            DevserverStatus::Connecting
        } else if row.online {
            DevserverStatus::Disconnected
        } else {
            DevserverStatus::Unreachable
        },
        library_id: feed.library_id_of(&id),
        id,
        url: gateway.url.clone(),
        host,
        port,
        label: row.label.clone(),
        script: String::new(),
        has_token: false,
        auto_hide_control: false,
        pending_signin: false,
        os,
        pretty_name,
        gateway_id: Some(gateway.id.clone()),
        gateway_url: gateway.url.clone(),
        shared: row.shared,
        native_trust_required: row.shared
            && !gateway.trusts_native(row.owner_user_id, &row.devserver_id),
        rows_hidden,
        connection_health,
    }
}

/// Whether the feed hides the rows of a connection the desktop holds,
/// because its workspace poll finds the devserver not answering. A down
/// mark on a row whose connection is gone (the connect script exited, or
/// the connection is being torn down) is not an outage the poll can end.
fn rows_hidden(id: &str, conns: &DevserverConns, feed: &crate::DevserverFeed) -> bool {
    conns.is_connected(id) && feed.is_down(id)
}

/// The connection health of a row whose connection the desktop holds, read
/// from its window feed; none for a row it does not hold, whatever reading a
/// connection being torn down still keeps.
fn connection_health(
    id: &str,
    conns: &DevserverConns,
    feed: &crate::DevserverFeed,
) -> Option<chan_server::ConnectionHealth> {
    if conns.is_connected(id) {
        feed.connection_health(id)
    } else {
        None
    }
}

/// chan-desktop's [`LocalColorStore`](chan_server::LocalColorStore): the local
/// library's pane-highlight colour persisted in the desktop config
/// (`~/.chan/desktop`, the same shared store the devserver registry and geometry
/// LRU use, so every write serializes through one lock). The host reads it when
/// minting local windows; the launcher's local-colour route writes it.
pub struct LocalColorConfig {
    store: Arc<Mutex<ConfigStore>>,
}

impl LocalColorConfig {
    pub fn new(store: Arc<Mutex<ConfigStore>>) -> Self {
        Self { store }
    }
}

impl chan_server::LocalColorStore for LocalColorConfig {
    fn get(&self) -> Option<String> {
        self.store
            .lock()
            .unwrap()
            .get()
            .ok()
            .and_then(|c| c.local_color)
    }

    fn set(&self, color: Option<String>) -> Result<(), String> {
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        cfg.local_color = color;
        store.save(&cfg).map_err(|e| e.to_string())
    }
}

/// chan-desktop's [`LocalThemeStore`](chan_server::LocalThemeStore): the
/// launcher's light/dark choice persisted in the desktop config (the same
/// shared store the local colour + devserver registry use, so every write
/// serializes through one lock). The host reads it when minting local terminal
/// windows; the launcher's local-theme route writes it.
pub struct LocalThemeConfig {
    store: Arc<Mutex<ConfigStore>>,
}

impl LocalThemeConfig {
    pub fn new(store: Arc<Mutex<ConfigStore>>) -> Self {
        Self { store }
    }
}

impl chan_server::LocalThemeStore for LocalThemeConfig {
    fn get(&self) -> Option<String> {
        self.store
            .lock()
            .unwrap()
            .get()
            .ok()
            .and_then(|c| c.launcher_theme)
    }

    fn set(&self, theme: Option<String>) -> Result<(), String> {
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        cfg.launcher_theme = theme;
        store.save(&cfg).map_err(|e| e.to_string())
    }
}

/// Normalize and validate the desktop dial URL from an explicit URL or the
/// launcher's host and port. The persisted URL identifies the connection.
fn devserver_url(input: &DevserverInput) -> Result<String, String> {
    if let Some(url) = input
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return crate::devserver::normalize_devserver_url(url);
    }
    let host = input.host.trim();
    if host.is_empty() {
        return Err("devserver host is required".to_string());
    }
    let url = format!("http://{host}:{}", input.port);
    crate::devserver::normalize_devserver_url(&url)
}

/// Project a stored devserver to the launcher entry, exposing host and port, token presence, live connection status, and cached feed metadata without exposing the token.
fn entry_from_devserver(
    d: &Devserver,
    conns: &DevserverConns,
    connecting: &Arc<Mutex<HashSet<String>>>,
    feed: &crate::DevserverFeed,
) -> DevserverEntry {
    // The desktop stores the dial URL (formed from the user's host+port); the wire
    // entry exposes host+port. A stored URL is always valid (add/update validate
    // it), so the parse should not fail; fall back defensively to (raw, 0).
    let (host, port) =
        crate::devserver::parse_devserver_url(&d.url).unwrap_or_else(|_| (d.url.clone(), 0));
    // The self-reported OS, cached in the feed at connect (empty before the first
    // connect or from a devserver too old to report it).
    let (os, pretty_name) = feed.os_of(&d.id).unwrap_or_default();
    DevserverEntry {
        id: d.id.clone(),
        // A row stored with its bearer in the URL (typed that way, or saved by
        // an older build) must not carry it onto the launcher wire, where the
        // token is write-only and reported only as `has_token`.
        url: display_devserver_url(&d.url),
        host,
        port,
        label: d.label.clone(),
        script: d.script.clone(),
        has_token: !d.token.is_empty(),
        status: if conns.is_connected(&d.id) {
            // The connection record exists, but if this devserver's window/color
            // feed sockets have gone down (the post-sleep half-open zombie, N
            // consecutive feed reconnect failures) report Unreachable instead of
            // a green Connected that the fresh-TCP workspace poll would otherwise
            // keep lit over a dead feed.
            if feed.is_unreachable(&d.id) {
                DevserverStatus::Unreachable
            } else {
                DevserverStatus::Connected
            }
        } else if connecting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&d.id)
        {
            DevserverStatus::Connecting
        } else {
            DevserverStatus::Disconnected
        },
        // Sign-in waits are gateway-level; a persisted row never waits, and
        // the key stays on the wire so the launcher parses it unconditionally.
        pending_signin: false,
        // The connected library id, learned from the live window feed (`None`
        // until this devserver is connected with ≥1 window). `pane_color` matches
        // a devserver window's `library_id` against this (in the feed) to resolve
        // its colour; the entry carries no colour (each library's colour is on
        // its own host).
        library_id: feed.library_id_of(&d.id),
        // Whether the control terminal auto-hides on connect success.
        auto_hide_control: d.auto_hide_control,
        // The launcher's machine icon + tooltip, from the devserver's self-report.
        os,
        pretty_name,
        // Plain configured rows carry no gateway provenance; gateway-roster
        // rows are synthesized with these set, not read from persisted config.
        gateway_id: None,
        gateway_url: String::new(),
        shared: false,
        native_trust_required: false,
        rows_hidden: rows_hidden(&d.id, conns, feed),
        connection_health: connection_health(&d.id, conns, feed),
    }
}

/// A devserver URL without its `?t=` bearer, for storage and for every
/// CLI-facing listing: the bearer rides the registry's write-only `token`
/// field, and a URL the CLI registered as `http://host:port/?t=...` must
/// not echo that token back through `chan devserver ls` or a refusal that
/// lists candidates. Other query parameters and the path are kept.
pub(crate) fn display_devserver_url(url: &str) -> String {
    let trimmed = url.trim();
    let Some((base, query)) = trimmed.split_once('?') else {
        return trimmed.to_string();
    };
    let (query, fragment) = match query.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (query, None),
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !pair.starts_with("t=") && *pair != "t")
        .collect();
    let mut out = base.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// The identity devserver `add` dedupes on: scheme + dial host + port.
/// Query and path are excluded on purpose: a stored URL may carry a `?t=`
/// bearer that a later register of the same endpoint omits, and the two
/// spellings still name one server.
pub(crate) fn endpoint_key(url: &str) -> Option<(String, String, u16)> {
    let (host, port) = crate::devserver::parse_devserver_url(url).ok()?;
    let scheme = url.trim().split("://").next()?.to_ascii_lowercase();
    Some((scheme, host, port))
}

impl DevserverRegistry for DevserverConfigRegistry {
    fn list(&self) -> Vec<DevserverEntry> {
        // Infallible by contract (mirrors the window feed): a read error
        // surfaces as an empty list, not a 500. Persisted rows first, then
        // one synthesized row per rostered gateway devserver - derived
        // deterministically from the config rows + the roster cache, so
        // repeated lists agree while nothing changed.
        let store = self.store.lock().unwrap();
        store
            .get()
            .map(|cfg| {
                let mut rows: Vec<DevserverEntry> = cfg
                    .devservers
                    .iter()
                    .map(|d| entry_from_devserver(d, &self.conns, &self.connecting, &self.feed))
                    .collect();
                for g in &cfg.gateways {
                    rows.extend(self.gateway_manager.roster(&g.id).iter().map(|r| {
                        entry_from_roster_row(g, r, &self.conns, &self.connecting, &self.feed)
                    }));
                }
                rows
            })
            .unwrap_or_default()
    }

    fn add(&self, input: DevserverInput) -> Result<DevserverEntry, String> {
        let url = devserver_url(&input)?;
        let token = input.token.unwrap_or_default().trim().to_string();
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        // Adding an endpoint that is already registered updates the row in
        // place instead of growing a twin: label, script, and token land on
        // the existing id, so `chan devserver register` is idempotent and a
        // URL/label target stays resolvable. `auto_hide_control` is left
        // alone on a merge -- it is a dialog choice about the stored row,
        // and the register handoff never carries a meaningful value for it.
        let key = endpoint_key(&url);
        if key.is_some() {
            if let Some(existing) = cfg
                .devservers
                .iter_mut()
                .find(|d| endpoint_key(&d.url) == key)
            {
                if let Some(label) = input.label {
                    existing.label = label;
                }
                if let Some(script) = input.script {
                    existing.script = script;
                }
                if !token.is_empty() {
                    existing.token = token;
                }
                let entry = existing.clone();
                store.save(&cfg).map_err(|e| e.to_string())?;
                return Ok(entry_from_devserver(
                    &entry,
                    &self.conns,
                    &self.connecting,
                    &self.feed,
                ));
            }
        }
        let entry = Devserver {
            id: uuid::Uuid::new_v4().to_string(),
            url,
            script: input.script.unwrap_or_default(),
            label: input.label.unwrap_or_default(),
            token,
            added_at: now_millis(),
            auto_hide_control: input.auto_hide_control,
            gateway_owner: None,
            gateway_devserver_id: None,
        };
        cfg.devservers.push(entry.clone());
        store.save(&cfg).map_err(|e| e.to_string())?;
        Ok(entry_from_devserver(
            &entry,
            &self.conns,
            &self.connecting,
            &self.feed,
        ))
    }

    fn update(&self, id: &str, input: DevserverInput) -> Result<Option<DevserverEntry>, String> {
        // Synthesized gateway rows carry no local config to edit; they are
        // not in the persisted vec, so the lookup below misses and the
        // route layer answers 404. Same for remove.
        let url = devserver_url(&input)?;
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        let Some(ds) = cfg.devservers.iter_mut().find(|d| d.id == id) else {
            return Ok(None);
        };
        ds.url = url;
        // label/script are full-replace (None/empty clears, which the display
        // path reads as "derive the label from the URL host" / "no script").
        ds.label = input.label.unwrap_or_default();
        ds.script = input.script.unwrap_or_default();
        // The auto-hide flag is full-replace like label/script (the edit form resubmits it).
        ds.auto_hide_control = input.auto_hide_control;
        // Token is write-only: the edit form can't echo the stored secret, so
        // blank/absent still means keep. `clear_token` is the explicit removal
        // path; a pasted replacement token wins over the checkbox.
        let replacement_token = input
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if let Some(tok) = replacement_token {
            ds.token = tok.to_string();
        } else if input.clear_token {
            ds.token.clear();
        }
        let entry = entry_from_devserver(ds, &self.conns, &self.connecting, &self.feed);
        store.save(&cfg).map_err(|e| e.to_string())?;
        Ok(Some(entry))
    }

    fn remove(&self, id: &str) -> Result<bool, String> {
        {
            let mut store = self.store.lock().unwrap();
            let mut cfg = store.get().map_err(|e| e.to_string())?;
            let before = cfg.devservers.len();
            cfg.devservers.retain(|d| d.id != id);
            if cfg.devservers.len() == before {
                return Ok(false);
            }
            store.save(&cfg).map_err(|e| e.to_string())?;
        }
        if let Some(pending_hides) = &self.pending_hides {
            pending_hides.clear_devserver(id);
        }
        // Row dropped: reap any live connection/windows so the HTTP DELETE
        // matches the Tauri command's teardown. The store lock is released
        // above first -- the teardown locks the other AppState maps, never the
        // store. A no-op when the devserver wasn't connected.
        if let Some(hook) = self.on_remove.get() {
            std::mem::drop(hook(id));
        }
        Ok(true)
    }
}

/// Normalize a gateway URL to its origin: scheme + host [+ non-default
/// port], path/query/fragment dropped. Rejects non-http(s) schemes and
/// hostless URLs; everything after the origin is user noise (a pasted
/// consent-page URL still yields the right gateway).
pub fn normalize_gateway_url(raw: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|e| format!("invalid gateway URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("gateway URL must be http(s)".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("gateway URL needs a host".to_string());
    }
    Ok(parsed.origin().ascii_serialization())
}

/// Mint a gateway id: `gw-` + 8 lowercase hex chars from the OS CSPRNG.
/// Callers dedup against the config's existing ids (four random bytes make
/// startup-collisions astronomically unlikely, but a config file is
/// forever).
fn mint_gateway_id() -> Result<String, String> {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).map_err(|e| format!("CSPRNG unavailable: {e}"))?;
    Ok(format!(
        "gw-{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3]
    ))
}

fn mint_unused_gateway_id(existing: &[Gateway]) -> Result<String, String> {
    loop {
        let id = mint_gateway_id()?;
        if !existing.iter().any(|g| g.id == id) {
            return Ok(id);
        }
    }
}

/// Side effect run after a gateway row is removed via the registry's
/// [`remove`](chan_server::GatewayRegistry::remove) (the HTTP `DELETE`
/// path), so that path runs the same cascade the Tauri command does (stop
/// the roster poll, tear down rostered connections, drop the roster rows).
/// Set once, after the Tauri `AppHandle` exists, via the shared
/// [`OnceLock`] cell -- mirror of [`DevserverRemoveHook`]. A no-op when the
/// gateway wasn't connected.
pub type GatewayRemoveHook = Arc<dyn Fn(&str) + Send + Sync>;

/// chan-desktop's [`GatewayRegistry`]
/// implementation -- the bridge the launcher's `/api/library/gateways`
/// routes reach through `WorkspaceHost::gateway_registry`. Wraps the SHARED
/// [`ConfigStore`] handle like [`DevserverConfigRegistry`], so gateway CRUD
/// serializes through the same lock as every other config write.
///
/// The volatile [`GatewayEntry`] fields
/// (`status`, `pending_signin`, `devserver_count`, `last_error`) project
/// from the gateway manager's runtime map.
pub struct GatewayConfigRegistry {
    store: Arc<Mutex<ConfigStore>>,
    /// Filled (once the `AppHandle` exists) with the cascade teardown;
    /// `remove` fires it after dropping a row. Empty until then (and on
    /// surfaces without live connections) -- `remove` then only drops the
    /// config row.
    on_remove: Arc<OnceLock<GatewayRemoveHook>>,
    /// The live runtime map (shared with `AppState.gateway_manager`), so
    /// `list` reports each row's connection state; a gateway without a
    /// runtime renders the disconnected defaults.
    manager: Arc<crate::gateway::GatewayManager>,
    /// Shared pending window hides; permanent gateway removal clears any
    /// entries recorded for synthesized devservers under this gateway id.
    pending_hides: Option<Arc<crate::window_watcher::PendingHideState>>,
}

impl GatewayConfigRegistry {
    pub fn new(
        store: Arc<Mutex<ConfigStore>>,
        on_remove: Arc<OnceLock<GatewayRemoveHook>>,
        manager: Arc<crate::gateway::GatewayManager>,
    ) -> Self {
        Self {
            store,
            on_remove,
            manager,
            pending_hides: None,
        }
    }

    pub(crate) fn with_pending_hides(
        mut self,
        pending_hides: Arc<crate::window_watcher::PendingHideState>,
    ) -> Self {
        self.pending_hides = Some(pending_hides);
        self
    }

    fn fabric(&self) -> Option<&crate::wireguard::WireguardFabric> {
        self.manager.wireguard().map(|fabric| fabric.as_ref())
    }

    /// Bring the fabric to the file a saved row names: an enabled row whose
    /// path changed adopts its file, a cleared path retires the row's
    /// tunnel, and an unchanged path or a disabled row starts nothing (a
    /// disabled row's connect adopts it). A refusal stays on the fabric,
    /// where the projection reads it as the row's `last_error`.
    fn follow_wireguard(&self, gw: &Gateway, previous: Option<&Path>) {
        let Some(fabric) = self.fabric() else {
            return;
        };
        match gw.wireguard.as_deref() {
            None if previous.is_some() => {
                fabric.retire(&gw.id);
            }
            Some(path) if gw.enabled && previous != Some(path) => {
                // adopt logs the refusal and keeps it on the row.
                let _ = fabric.adopt(&gw.id, path, gw.host_routes());
            }
            _ => {}
        }
    }
}

fn entry_from_gateway(
    g: &Gateway,
    view: Option<crate::gateway::GatewayRuntimeView>,
    wireguard: Option<&crate::wireguard::WireguardFabric>,
) -> GatewayEntry {
    let view = view.unwrap_or_default();
    let file = g.wireguard.as_deref();
    let wireguard = wireguard
        .map(|fabric| fabric.view(&g.id, g.wireguard_source()))
        .unwrap_or_default();
    GatewayEntry {
        id: g.id.clone(),
        url: g.url.clone(),
        label: g.label.clone(),
        enabled: g.enabled,
        status: view.status,
        pending_signin: view.pending_signin,
        devserver_count: view.devserver_count,
        // A row whose file was refused has no runtime to carry the reason,
        // so the projection carries it until a connect sets its own; so
        // does every row with a file while the proxy could not bind.
        last_error: view.last_error.or(wireguard.connect_refusal),
        wireguard: file.map(|path| path.display().to_string()),
        wireguard_status: wireguard.status,
        wireguard_ingresses: wireguard.ingresses,
        wireguard_public_key: g.wireguard_public_key.clone(),
        wireguard_enrolled: g.wireguard_public_key.is_some()
            && g.wireguard_enrolled_key == g.wireguard_public_key,
    }
}

/// The WireGuard file of an add or update payload: absent or blank is none;
/// otherwise an absolute path, or one under `~/` as a form is typed, that
/// the shared reader accepts now. Reading it here refuses a bad file where
/// the launcher can show the reader's message, rather than at the next
/// start; the message names the path, the line and the key, never a value.
pub(crate) fn validate_wireguard_file(raw: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let path = match raw.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()
            .ok_or_else(|| "WireGuard: no home directory to resolve ~ against".to_string())?
            .join(rest),
        None => PathBuf::from(raw),
    };
    if !path.is_absolute() {
        return Err(format!("WireGuard: the file path must be absolute: {raw}"));
    }
    chan_wireguard::config::read_file(&path).map_err(|e| format!("WireGuard: {e}"))?;
    Ok(Some(path))
}

impl GatewayRegistry for GatewayConfigRegistry {
    fn list(&self) -> Vec<GatewayEntry> {
        // Infallible by contract (mirrors the devserver list): a read error
        // surfaces as an empty list, not a 500.
        let store = self.store.lock().unwrap();
        store
            .get()
            .map(|cfg| {
                cfg.gateways
                    .iter()
                    .map(|g| entry_from_gateway(g, self.manager.view(&g.id), self.fabric()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn add(&self, input: GatewayInput) -> Result<GatewayEntry, String> {
        let url = normalize_gateway_url(&input.url)?;
        let wireguard = validate_wireguard_file(input.wireguard.as_deref())?;
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        if cfg.gateways.iter().any(|g| g.url == url) {
            return Err(format!("gateway already configured: {url}"));
        }
        let gw = Gateway {
            id: mint_unused_gateway_id(&cfg.gateways)?,
            url,
            label: input.label.unwrap_or_default().trim().to_string(),
            enabled: true,
            added_at: now_millis(),
            native_trust: Vec::new(),
            wireguard,
            wireguard_public_key: None,
            wireguard_enrolled_key: None,
            wireguard_enrollment: None,
            wireguard_cleanup: None,
            wireguard_hosts: Vec::new(),
        };
        cfg.gateways.push(gw.clone());
        store.save(&cfg).map_err(|e| e.to_string())?;
        // After the save, still under the store's lock, so the fabric takes
        // a row's saves in the order they were written.
        self.follow_wireguard(&gw, None);
        Ok(entry_from_gateway(&gw, None, self.fabric()))
    }

    fn update(&self, id: &str, input: GatewayInput) -> Result<Option<GatewayEntry>, String> {
        let wireguard = validate_wireguard_file(input.wireguard.as_deref())?;
        let mut store = self.store.lock().unwrap();
        let mut cfg = store.get().map_err(|e| e.to_string())?;
        let Some(gw) = cfg.gateways.iter_mut().find(|g| g.id == id) else {
            return Ok(None);
        };
        // The URL is the gateway's identity (the keyring PAT and the
        // synthesized row ids key off it), so update refuses a different
        // origin; an empty url means keep. Changing the origin is a
        // remove + re-add.
        if !input.url.trim().is_empty() && normalize_gateway_url(&input.url)? != gw.url {
            return Err("gateway URL is immutable; remove and re-add to change it".to_string());
        }
        // Label is full-replace: empty clears, and the badge derives from
        // the URL host again.
        gw.label = input.label.unwrap_or_default().trim().to_string();
        // The file is full-replace like the label, and the fabric follows
        // it once the row is saved.
        let previous = std::mem::replace(&mut gw.wireguard, wireguard);
        // A changed manual file replaces the enrolled parameters and map.
        // An unchanged empty field preserves an enrollment without a file.
        // Clearing a file also clears its enrolled key marker.
        if gw.wireguard != previous {
            gw.wireguard_hosts.clear();
            gw.wireguard_enrollment = None;
            if gw.wireguard.is_none() {
                gw.wireguard_enrolled_key = None;
            }
        }
        let gw = gw.clone();
        store.save(&cfg).map_err(|e| e.to_string())?;
        if previous.as_deref() != gw.wireguard.as_deref() {
            self.manager.clear_discovery_error(id);
        }
        self.follow_wireguard(&gw, previous.as_deref());
        Ok(Some(entry_from_gateway(
            &gw,
            self.manager.view(id),
            self.fabric(),
        )))
    }

    fn remove(&self, id: &str) -> Result<bool, String> {
        let keys = {
            let mut store = self.store.lock().unwrap();
            let mut cfg = store.get().map_err(|e| e.to_string())?;
            let before = cfg.gateways.len();
            cfg.gateways.retain(|g| g.id != id);
            if cfg.gateways.len() == before {
                return Ok(false);
            }
            store.save(&cfg).map_err(|e| e.to_string())?;
            store.wireguard_dir()
        };
        if let Some(pending_hides) = &self.pending_hides {
            pending_hides.clear_devservers_matching(|ds_id| {
                crate::gateway::parse_synthesized_id(ds_id).is_some_and(|(gw_id, _, _)| gw_id == id)
            });
        }
        // Row dropped: run the cascade so the HTTP DELETE matches the Tauri
        // command's teardown. Release the store first: every cascade takes it
        // before locking gateway state.
        if let Some(hook) = self.on_remove.get() {
            hook(id);
        }
        if let Some(fabric) = self.fabric() {
            fabric.retire(id);
        }
        // The row's key and client file go with it. The row is gone either
        // way, so a file that cannot be deleted is logged, not refused.
        if let Err(e) = crate::wireguard_keys::remove(&keys, id) {
            tracing::warn!(gateway = %id, dir = %keys.display(), error = %e, "removing the gateway's WireGuard files");
        }
        Ok(true)
    }
}

/// Generate a WireGuard key pair for gateway `id` (the Gateways form's
/// Generate WireGuard key action, over the desktop bridge): discover the
/// gateway, refuse when its discovery offers no enrollment, then write the
/// private half to the row's key file and store the public half on the row
/// in one save, replacing any earlier key. A replaced key reads as not
/// enrolled. The key file is written and the row saved under the store's
/// lock, so concurrent generations serialize and the last one's key is both
/// the file's and the row's; nothing is written before the discovery
/// answers.
pub(crate) async fn generate_wireguard_key(
    store: &Arc<Mutex<ConfigStore>>,
    manager: &crate::gateway::GatewayManager,
    id: &str,
) -> Result<WireguardKeyOutcome, String> {
    let url = {
        let cfg = store.lock().unwrap().get().map_err(|e| e.to_string())?;
        match cfg.gateways.iter().find(|g| g.id == id) {
            Some(gw) => gw.url.clone(),
            None => return Ok(WireguardKeyOutcome::NotFound),
        }
    };
    let discovery = crate::devserver::discover_gateway(&url)
        .await
        .map_err(|e| format!("gateway discovery failed: {e}"))?;
    if discovery.wireguard.is_none() {
        return Ok(WireguardKeyOutcome::NotOffered);
    }
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    // The URL is immutable, so the row found again is the one discovered,
    // unless it was removed meanwhile.
    let Some(gw) = cfg.gateways.iter_mut().find(|g| g.id == id) else {
        return Ok(WireguardKeyOutcome::NotFound);
    };
    let public = crate::wireguard_keys::generate(&guard.wireguard_dir(), id)?;
    gw.wireguard_public_key = Some(public);
    let gw = gw.clone();
    guard.save(&cfg).map_err(|e| e.to_string())?;
    drop(guard);
    tracing::info!(gateway = %id, "gateway WireGuard key generated");
    Ok(WireguardKeyOutcome::Generated(Box::new(
        entry_from_gateway(
            &gw,
            manager.view(id),
            manager.wireguard().map(|fabric| fabric.as_ref()),
        ),
    )))
}

/// The row state a credential commit can restore. The optional legacy file
/// digest identifies the obsolete file without retaining private material.
pub(crate) struct RecordedEnrollment {
    written: WireguardEnrollment,
    key: String,
    prior_file: Option<PathBuf>,
    prior_key: Option<String>,
    prior_psk: Option<Vec<u8>>,
    prior_hosts: Vec<WireguardHost>,
    prior_enrollment: Option<WireguardEnrollment>,
    legacy_file: Option<WireguardCleanup>,
}

impl Drop for RecordedEnrollment {
    fn drop(&mut self) {
        if let Some(psk) = self.prior_psk.as_mut() {
            zeroize::Zeroize::zeroize(psk);
        }
    }
}

/// Save public enrollment parameters atomically, then adopt the row. The
/// generated key is read and validated but never rewritten by sign-in; any
/// preshared key is persisted to `<gateway_id>.psk` (0600) and restored if
/// the commit is undone.
pub(crate) fn record_wireguard_enrollment(
    store: &Arc<Mutex<ConfigStore>>,
    manager: &crate::gateway::GatewayManager,
    id: &str,
    enrollment: crate::wireguard_keys::Enrollment,
) -> Result<(RecordedEnrollment, Option<Result<String, String>>), String> {
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    let Some(gw) = cfg.gateways.iter_mut().find(|g| g.id == id) else {
        return Err(format!("no gateway {id}"));
    };
    if gw
        .wireguard_public_key
        .as_ref()
        .is_some_and(|key| key != &enrollment.public_key)
    {
        return Err(
            "sign-in failed: the WireGuard key changed during sign-in; connect again to enroll it"
                .into(),
        );
    }
    let dir = guard.wireguard_dir();
    let prior_psk = crate::wireguard_keys::read_raw_psk_file(&dir, id)?;
    crate::wireguard_keys::write_psk(&dir, id, enrollment.config.peer.preshared_key.as_ref())?;
    let source = crate::wireguard_keys::key_path(&dir, id);
    let parameters = enrollment.parameters(source);
    if let Err(err) = parameters.configs(&enrollment.public_key) {
        let _ = crate::wireguard_keys::restore_raw_psk_file(&dir, id, prior_psk.as_deref());
        return Err(err);
    }
    let old_conf = crate::wireguard_keys::conf_path(&dir, id);
    let legacy_file = if gw.wireguard.as_deref() == Some(old_conf.as_path()) {
        match crate::wireguard_keys::read_client_file(&old_conf) {
            Ok(bytes) => bytes.map(|bytes| WireguardCleanup::new(old_conf, &bytes)),
            Err(err) => {
                let _ = crate::wireguard_keys::restore_raw_psk_file(&dir, id, prior_psk.as_deref());
                return Err(err);
            }
        }
    } else {
        None
    };
    let recorded = RecordedEnrollment {
        written: parameters.clone(),
        key: enrollment.public_key.clone(),
        prior_file: gw.wireguard.take(),
        prior_key: gw.wireguard_enrolled_key.clone(),
        prior_psk,
        prior_hosts: std::mem::take(&mut gw.wireguard_hosts),
        prior_enrollment: gw.wireguard_enrollment.replace(parameters),
        legacy_file,
    };
    gw.wireguard_enrolled_key = Some(enrollment.public_key.clone());
    let gw = gw.clone();
    if let Err(err) = guard.save(&cfg).map_err(|e| e.to_string()) {
        let _ =
            crate::wireguard_keys::restore_raw_psk_file(&dir, id, recorded.prior_psk.as_deref());
        return Err(err);
    }
    let adopted = manager.wireguard().map(|fabric| {
        fabric.retire(id);
        fabric
            .adopt_gateway(&gw)
            .expect("an enrolled row has a source")
    });
    Ok((recorded, adopted))
}

/// Restore only the enrollment this commit still owns. Other row fields,
/// a later enrollment and every key file are left as they are.
pub(crate) fn restore_wireguard_enrollment(
    store: &Arc<Mutex<ConfigStore>>,
    manager: &crate::gateway::GatewayManager,
    id: &str,
    recorded: &RecordedEnrollment,
) -> Result<(), String> {
    let mut guard = store.lock().unwrap();
    let dir = guard.wireguard_dir();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    if let Some(gw) = cfg
        .gateways
        .iter_mut()
        .find(|g| g.id == id && owns_enrollment(g, recorded))
    {
        crate::wireguard_keys::restore_raw_psk_file(&dir, id, recorded.prior_psk.as_deref())?;
        gw.wireguard = recorded.prior_file.clone();
        gw.wireguard_enrolled_key = recorded.prior_key.clone();
        gw.wireguard_hosts = recorded.prior_hosts.clone();
        gw.wireguard_enrollment = recorded.prior_enrollment.clone();
        let gw = gw.clone();
        guard.save(&cfg).map_err(|e| e.to_string())?;
        if let Some(fabric) = manager.wireguard() {
            fabric.retire(id);
            if gw.enabled {
                let _ = fabric.adopt_gateway(&gw);
            }
        }
    }
    Ok(())
}

fn owns_enrollment(gw: &Gateway, recorded: &RecordedEnrollment) -> bool {
    gw.wireguard.is_none()
        && gw.wireguard_enrolled_key.as_deref() == Some(recorded.key.as_str())
        && gw.wireguard_enrollment.as_ref() == Some(&recorded.written)
        && gw.wireguard_hosts.is_empty()
}

/// Once the token and row are kept, persist byte ownership before removing
/// the obsolete client file. A later enrollment cannot lose this retry.
pub(crate) fn finish_wireguard_enrollment(
    store: &Arc<Mutex<ConfigStore>>,
    id: &str,
    recorded: &RecordedEnrollment,
) -> Result<(), String> {
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    let Some(gw) = cfg
        .gateways
        .iter_mut()
        .find(|g| g.id == id && owns_enrollment(g, recorded))
    else {
        return Ok(());
    };
    if let Some(pending) = &recorded.legacy_file {
        gw.wireguard_cleanup = Some(pending.clone());
        guard.save(&cfg).map_err(|e| e.to_string())?;
    }
    retry_wireguard_cleanup_locked(&mut guard, &mut cfg, id)
}

/// Retry a kept enrollment's obsolete file after a successful connect.
pub(crate) fn retry_wireguard_cleanup(
    store: &Arc<Mutex<ConfigStore>>,
    id: &str,
) -> Result<(), String> {
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    retry_wireguard_cleanup_locked(&mut guard, &mut cfg, id)
}

fn retry_wireguard_cleanup_locked(
    store: &mut ConfigStore,
    cfg: &mut Config,
    id: &str,
) -> Result<(), String> {
    let Some(gw) = cfg.gateways.iter_mut().find(|g| g.id == id) else {
        return Ok(());
    };
    let Some(pending) = &gw.wireguard_cleanup else {
        return Ok(());
    };
    // A saved path is never authority to remove another file, or a file
    // the operator has selected as the row's active manual source.
    let replaced = if pending.path != crate::wireguard_keys::conf_path(&store.wireguard_dir(), id)
        || gw.wireguard.as_deref() == Some(pending.path.as_path())
    {
        true
    } else if let Some(bytes) = crate::wireguard_keys::read_client_file(&pending.path)? {
        if WireguardCleanup::new(pending.path.clone(), &bytes).sha256 != pending.sha256 {
            true
        } else {
            match fs::remove_file(&pending.path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "WireGuard: removing {}: {error}",
                        pending.path.display()
                    ))
                }
            }
            false
        }
    } else {
        false
    };
    let pending = gw.wireguard_cleanup.take();
    if let Err(error) = store.save(cfg) {
        cfg.gateways
            .iter_mut()
            .find(|gw| gw.id == id)
            .expect("cleanup row remains present")
            .wireguard_cleanup = pending;
        return Err(error.to_string());
    }
    if replaced {
        tracing::warn!(gateway = %id, "keeping a replaced or active WireGuard client file; obsolete cleanup cleared");
    } else {
        tracing::info!(gateway = %id, "obsolete WireGuard client file gone; cleanup cleared");
    }
    Ok(())
}

/// Convert owned enrollment files whose private key still matches the key
/// file and enrolled key. Hand-written files and a regenerated or edited
/// key keep their existing tunnel until a successful re-enrollment.
pub(crate) fn migrate_wireguard_enrollments(
    store: &Arc<Mutex<ConfigStore>>,
) -> Result<usize, String> {
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    let dir = guard.wireguard_dir();
    let mut converted_count = 0;
    for gw in &mut cfg.gateways {
        let owned = crate::wireguard_keys::conf_path(&dir, &gw.id);
        if gw.wireguard_enrollment.is_some() || gw.wireguard.as_deref() != Some(owned.as_path()) {
            continue;
        }
        let Some(key) = &gw.wireguard_enrolled_key else {
            continue;
        };
        let converted = || -> Result<_, String> {
            let Some(before) = crate::wireguard_keys::read_client_file(&owned)? else {
                return Ok(None);
            };
            let Some(parameters) =
                crate::wireguard_keys::migrate_file(&dir, &gw.id, key, &gw.wireguard_hosts)?
            else {
                return Ok(None);
            };
            // The row must describe the same file whose bytes cleanup owns.
            if Some(&before) != crate::wireguard_keys::read_client_file(&owned)?.as_ref() {
                return Ok(None);
            }
            Ok(Some((parameters, before)))
        };
        let (parameters, bytes) = match converted() {
            Ok(Some(converted)) => converted,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(gateway = %gw.id, %error, "keeping the existing WireGuard enrollment file");
                continue;
            }
        };
        gw.wireguard = None;
        gw.wireguard_hosts.clear();
        gw.wireguard_enrollment = Some(parameters);
        gw.wireguard_cleanup = Some(WireguardCleanup::new(owned, &bytes));
        converted_count += 1;
    }
    if converted_count > 0 {
        guard.save(&cfg).map_err(|e| e.to_string())?;
    }
    let pending: Vec<_> = cfg
        .gateways
        .iter()
        .filter(|gw| gw.wireguard_cleanup.is_some())
        .map(|gw| gw.id.clone())
        .collect();
    for id in pending {
        if let Err(error) = retry_wireguard_cleanup_locked(&mut guard, &mut cfg, &id) {
            tracing::warn!(gateway = %id, %error, "keeping the obsolete WireGuard enrollment file for a cleanup retry");
        }
    }
    Ok(converted_count)
}

/// What the one-shot legacy migration did, for the startup log and the
/// launcher's info notice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayMigration {
    /// Gateways created from legacy rows (rows merged into a pre-existing
    /// gateway entry create nothing but still count as converted).
    pub created: Vec<Gateway>,
    /// Legacy devserver rows dropped after conversion.
    pub converted_rows: usize,
    /// Rows kept as plain devservers with their legacy markers cleared
    /// (their URL no longer parses). Counted separately because the
    /// clearing alone must still persist, or every startup re-visits
    /// those rows.
    pub cleared_marker_rows: usize,
}

impl GatewayMigration {
    pub fn changed(&self) -> bool {
        self.converted_rows > 0 || self.cleared_marker_rows > 0
    }
}

/// Convert devserver rows recorded by the pick-one gateway flow
/// (`gateway_owner`/`gateway_devserver_id` set) into [`Gateway`] entries,
/// dropping the rows: the gateway's roster now supplies its devservers, so
/// a persisted per-devserver row would shadow the synthesized one. Rows
/// pointing at the same origin merge into one gateway (first non-empty
/// label wins); an origin already configured merges into that entry. A row
/// whose URL no longer parses keeps its devserver row (gateway markers
/// cleared) rather than losing user data -- the raw-dial backstop re-flags
/// it as a gateway at connect time.
///
/// Pure over [`Config`] so the shapes are table-testable; the startup
/// driver persists only when something converted.
fn split_legacy_gateway_rows(cfg: &mut Config) -> GatewayMigration {
    let devservers = std::mem::take(&mut cfg.devservers);
    let mut outcome = GatewayMigration::default();
    for mut row in devservers {
        if row.gateway_owner.is_none() && row.gateway_devserver_id.is_none() {
            cfg.devservers.push(row);
            continue;
        }
        let Ok(origin) = normalize_gateway_url(&row.url) else {
            row.gateway_owner = None;
            row.gateway_devserver_id = None;
            outcome.cleared_marker_rows += 1;
            cfg.devservers.push(row);
            continue;
        };
        outcome.converted_rows += 1;
        if let Some(existing) = cfg.gateways.iter_mut().find(|g| g.url == origin) {
            if existing.label.is_empty() && !row.label.is_empty() {
                existing.label = row.label;
            }
            continue;
        }
        let Ok(id) = mint_unused_gateway_id(&cfg.gateways) else {
            // No CSPRNG, no id: keep the row untouched and let a later
            // startup retry the conversion.
            outcome.converted_rows -= 1;
            cfg.devservers.push(row);
            continue;
        };
        let gw = Gateway {
            id,
            url: origin,
            label: row.label,
            enabled: true,
            added_at: row.added_at,
            native_trust: Vec::new(),
            wireguard: None,
            wireguard_public_key: None,
            wireguard_enrolled_key: None,
            wireguard_enrollment: None,
            wireguard_cleanup: None,
            wireguard_hosts: Vec::new(),
        };
        cfg.gateways.push(gw.clone());
        outcome.created.push(gw);
    }
    outcome
}

/// Convert one persisted devserver row into a gateway entry: the row's
/// URL origin becomes (or merges into, first non-empty label winning) a
/// gateway, and the row is dropped - the gateway's roster supplies its
/// devservers from here on. The `chan serve` handoff probe calls this when
/// a just-registered URL answers as a gateway. `Ok(None)` when no row has
/// `id` (removed meanwhile); an unparseable row URL is an error and the
/// config stays untouched.
pub fn convert_devserver_row_to_gateway(
    store: &Arc<Mutex<ConfigStore>>,
    id: &str,
) -> Result<Option<Gateway>, String> {
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get().map_err(|e| e.to_string())?;
    let Some(pos) = cfg.devservers.iter().position(|d| d.id == id) else {
        return Ok(None);
    };
    let row = cfg.devservers.remove(pos);
    let origin = normalize_gateway_url(&row.url)?;
    let gw = if let Some(existing) = cfg.gateways.iter_mut().find(|g| g.url == origin) {
        if existing.label.is_empty() && !row.label.is_empty() {
            existing.label = row.label;
        }
        existing.clone()
    } else {
        let gw = Gateway {
            id: mint_unused_gateway_id(&cfg.gateways)?,
            url: origin,
            label: row.label,
            enabled: true,
            added_at: row.added_at,
            native_trust: Vec::new(),
            wireguard: None,
            wireguard_public_key: None,
            wireguard_enrolled_key: None,
            wireguard_enrollment: None,
            wireguard_cleanup: None,
            wireguard_hosts: Vec::new(),
        };
        cfg.gateways.push(gw.clone());
        gw
    };
    guard.save(&cfg).map_err(|e| e.to_string())?;
    Ok(Some(gw))
}

/// One-shot startup migration driver: runs right after the [`ConfigStore`]
/// exists, before any registry or connection reads the config
/// (single-threaded), and saves atomically only when rows converted. A
/// config read/write error leaves the file untouched; the caller logs and
/// the next startup retries.
pub fn migrate_legacy_gateway_rows(
    store: &Arc<Mutex<ConfigStore>>,
) -> io::Result<GatewayMigration> {
    let mut guard = store.lock().unwrap();
    let mut cfg = guard.get()?;
    let outcome = split_legacy_gateway_rows(&mut cfg);
    if outcome.changed() {
        guard.save(&cfg)?;
    }
    Ok(outcome)
}

/// Order-independent monitor signature: the monitor count plus each monitor's
/// SIZE and scale factor, sorted so the OS reporting monitors in a different
/// order doesn't change the string. The scale is stringified (`{:.2}`) so float
/// equality never bites.
///
/// Monitor POSITION is deliberately excluded: macOS anchors the global
/// coordinate space at the Main display, so making a display the Main one (or
/// the menu bar moving) re-origins every monitor's position WITHOUT any hardware
/// change. Keying on position made a same-hardware hide+reopen mismatch and fall
/// through to the size-only path. Size + scale identify the hardware layout;
/// where a window lands is the stored geometry's job (the apply path clamps the
/// restored position to the monitor it belongs to).
pub fn monitor_signature(mons: &[MonitorDesc]) -> String {
    let mut parts: Vec<String> = mons
        .iter()
        .map(|m| format!("{}x{}@{:.2}", m.w, m.h, m.scale))
        .collect();
    parts.sort();
    format!("{}|{}", mons.len(), parts.join("|"))
}

/// Upsert a freshly-captured geometry into the window's per-signature LRU and
/// move the window's record to the front. The new signature replaces any prior
/// entry for the same signature (dedup) and goes to the front, capped at
/// [`MAX_WINDOW_GEOMETRIES`] so flipping monitor layouts and back keeps each
/// layout's own geometry. The records stack is capped at
/// [`MAX_WINDOW_GEOMETRY_RECORDS`]
/// windows. Best-effort callers save afterwards; this only mutates `cfg`.
pub fn push_window_geometry(cfg: &mut Config, label: &str, mut geom: WindowGeometry) {
    if geom.saved_at == 0 {
        geom.saved_at = now_millis();
    }
    let saved_at = geom.saved_at;
    if let Some(pos) = cfg
        .window_geometry
        .iter()
        .position(|r| r.window_label == label)
    {
        let mut rec = cfg.window_geometry.remove(pos);
        rec.geometries.retain(|g| g.monitor_sig != geom.monitor_sig);
        rec.geometries.insert(0, geom);
        rec.geometries.truncate(MAX_WINDOW_GEOMETRIES);
        rec.saved_at = saved_at;
        cfg.window_geometry.insert(0, rec);
    } else {
        cfg.window_geometry.insert(
            0,
            WindowGeometryRecord {
                window_label: label.to_string(),
                geometries: vec![geom],
                saved_at,
            },
        );
    }
    cfg.window_geometry.truncate(MAX_WINDOW_GEOMETRY_RECORDS);
}

/// Resolve the geometry to apply for `label` under `current_sig`: an exact
/// signature match returns [`GeometryMatch::Exact`]; otherwise the most-recent
/// stored geometry is returned as [`GeometryMatch::Fallback`]. `None` when
/// nothing is stored for the label.
pub fn lookup_window_geometry(
    cfg: &Config,
    label: &str,
    current_sig: &str,
) -> Option<GeometryMatch> {
    let rec = cfg
        .window_geometry
        .iter()
        .find(|r| r.window_label == label)?;
    if let Some(g) = rec.geometries.iter().find(|g| g.monitor_sig == current_sig) {
        return Some(GeometryMatch::Exact(g.clone()));
    }
    rec.geometries.first().cloned().map(GeometryMatch::Fallback)
}

/// Intersection AREA of two rects (each `(x, y, w, h)`), in px². `i64` so the
/// product can't overflow `i32`. Zero when the rects don't overlap.
fn intersect_area(a: (i32, i32, u32, u32), b: (i32, i32, u32, u32)) -> i64 {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;
    let ix1 = ax.max(bx) as i64;
    let iy1 = ay.max(by) as i64;
    let ix2 = (ax as i64 + aw as i64).min(bx as i64 + bw as i64);
    let iy2 = (ay as i64 + ah as i64).min(by as i64 + bh as i64);
    (ix2 - ix1).max(0) * (iy2 - iy1).max(0)
}

/// Index of the monitor a stored window rect belongs to: the one whose FULL
/// bounds overlap the rect the most. `None` when the rect overlaps no monitor
/// (stored fully off every current screen -- the caller then falls back to the
/// union box). Identifies "which screen is this window on" so the restore clamps
/// to THAT monitor's work area instead of the primary's.
pub fn monitor_for_rect(mons: &[MonitorDesc], x: i32, y: i32, w: u32, h: u32) -> Option<usize> {
    let mut best: Option<(usize, i64)> = None;
    for (i, m) in mons.iter().enumerate() {
        let area = intersect_area((x, y, w, h), (m.x, m.y, m.w, m.h));
        if area > 0 && best.is_none_or(|(_, a)| area > a) {
            best = Some((i, area));
        }
    }
    best.map(|(i, _)| i)
}

/// A monitor's WORK area as a `(min_x, min_y, max_x, max_y)` clamp box.
pub fn work_area_bbox(m: &MonitorDesc) -> (i32, i32, i32, i32) {
    (
        m.work_x,
        m.work_y,
        m.work_x + m.work_w as i32,
        m.work_y + m.work_h as i32,
    )
}

/// Bounding box `(min_x, min_y, max_x, max_y)` of every monitor's WORK area, or
/// `None` when there are no monitors. The clamp keeps a restored window inside
/// this box so it can't open off the visible desktop.
pub fn union_work_bbox(mons: &[MonitorDesc]) -> Option<(i32, i32, i32, i32)> {
    if mons.is_empty() {
        return None;
    }
    let min_x = mons.iter().map(|m| m.work_x).min().unwrap();
    let min_y = mons.iter().map(|m| m.work_y).min().unwrap();
    let max_x = mons
        .iter()
        .map(|m| m.work_x + m.work_w as i32)
        .max()
        .unwrap();
    let max_y = mons
        .iter()
        .map(|m| m.work_y + m.work_h as i32)
        .max()
        .unwrap();
    Some((min_x, min_y, max_x, max_y))
}

/// Clamp a window rect so the WHOLE window stays inside the work-area bounding
/// box: shrink the size to fit if larger, then pull the top-left back so the
/// window can't open off the visible desktop. For a signature MATCH this is a
/// near-no-op (the stored rect was valid then); it earns its keep when the work
/// area shrank under the same physical layout (a dock / taskbar appeared).
pub fn clamp_rect_to_bbox(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    bbox: (i32, i32, i32, i32),
) -> (i32, i32, u32, u32) {
    let (min_x, min_y, max_x, max_y) = bbox;
    let bw = (max_x - min_x).max(0) as u32;
    let bh = (max_y - min_y).max(0) as u32;
    let w = w.min(bw).max(1);
    let h = h.min(bh).max(1);
    // Highest top-left that still fits the window inside the bbox.
    let max_x_pos = (max_x - w as i32).max(min_x);
    let max_y_pos = (max_y - h as i32).max(min_y);
    let cx = x.clamp(min_x, max_x_pos);
    let cy = y.clamp(min_y, max_y_pos);
    (cx, cy, w, h)
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// chan-desktop keeps its config under `~/.chan/desktop/` -- the same
/// `~/.chan` home as the CLI registry (`config.toml`), not a separate
/// OS app-data directory. On Windows that resolves to
/// `%USERPROFILE%\.chan\desktop\config.json`.
fn config_path() -> io::Result<PathBuf> {
    Ok(chan_workspace::paths::config_dir()
        .join("desktop")
        .join("config.json"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn client_session_name_defaults_to_empty() {
        let missing: super::Config = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.client_session_name, "");
        assert_eq!(super::Config::default().client_session_name, "");
        assert_eq!(
            serde_json::to_value(missing).unwrap()["client_session_name"],
            ""
        );
    }

    #[test]
    fn client_session_name_round_trips_through_unrelated_saves() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = super::ConfigStore::at_path(dir.path().join("config.json"));
        let cfg: super::Config = serde_json::from_value(serde_json::json!({
            "client_session_name": "  Work & home  "
        }))
        .unwrap();
        store.save(&cfg).unwrap();
        store.save_embedded_port_if_absent(8787).unwrap();
        let read = serde_json::to_value(store.get().unwrap()).unwrap();
        assert_eq!(read["client_session_name"], "  Work & home  ");
        assert_eq!(read["embedded_port"], 8787);
    }

    #[test]
    fn display_devserver_url_drops_only_the_bearer() {
        use super::display_devserver_url;
        assert_eq!(
            display_devserver_url("http://127.0.0.1:8787/?t=tok_abc"),
            "http://127.0.0.1:8787/"
        );
        assert_eq!(
            display_devserver_url("https://box.example.com:8787/?t=tok&x=1#f"),
            "https://box.example.com:8787/?x=1#f"
        );
        assert_eq!(
            display_devserver_url("http://127.0.0.1:8787"),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            display_devserver_url(" http://127.0.0.1:8787/?token=keep "),
            "http://127.0.0.1:8787/?token=keep"
        );
    }

    use super::*;
    use chan_server::GatewayStatus;

    fn empty_connecting() -> Arc<Mutex<HashSet<String>>> {
        Arc::new(Mutex::new(HashSet::new()))
    }

    #[test]
    fn config_loads_and_drops_unknown_outbound_and_window_config_rows() {
        let raw = r##"{
            "outbound": [{
                "id": "remote-1",
                "url": "http://127.0.0.1:4000/?t=abc",
                "label": "old remote",
                "added_at": 42
            }],
            "window_configs": [{
                "key": "workspace-old-1",
                "zoom_level": 1.25,
                "url_hash": "#history"
            }],
            "local_color": "#123456"
        }"##;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, raw).unwrap();
        let mut store = ConfigStore::at_path(path.clone());
        let cfg = store.get().expect("load config with unknown rows");
        assert_eq!(cfg.local_color.as_deref(), Some("#123456"));
        store.save(&cfg).unwrap();
        let saved = std::fs::read_to_string(path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert!(value.get("outbound").is_none());
        assert!(value.get("window_configs").is_none());
    }

    #[test]
    fn config_defaults_devservers_empty() {
        let cfg = Config::default();
        assert!(cfg.devservers.is_empty());
    }

    #[test]
    fn config_loads_without_devservers_field() {
        // A config.json that predates devservers must still load: serde
        // reads the missing key as the empty set so the load never fails
        // and drops the rest of the config.
        let raw = r#"{}"#;
        let cfg: Config = serde_json::from_str(raw).expect("load without devservers");
        assert!(cfg.devservers.is_empty());
    }

    #[test]
    fn config_devservers_round_trip() {
        let cfg = Config {
            devservers: vec![Devserver {
                id: "ds-1".into(),
                url: "http://127.0.0.1:8787".into(),
                script: "ssh box -L 8787:localhost:8787 chan devserver".into(),
                label: "lab box".into(),
                token: "tok_secret".into(),
                added_at: 42,
                auto_hide_control: true,
                gateway_owner: Some("alice".into()),
                gateway_devserver_id: Some("a".repeat(64)),
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: Config = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.devservers, cfg.devservers);
    }

    #[test]
    fn embedded_port_defaults_and_survives_shared_config_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(path)));
        assert_eq!(store.lock().unwrap().get().unwrap().embedded_port, None);
        store
            .lock()
            .unwrap()
            .save_embedded_port_if_absent(43210)
            .unwrap();
        let theme = LocalThemeConfig::new(Arc::clone(&store));
        chan_server::LocalThemeStore::set(&theme, Some("dark".into())).unwrap();
        let config = store.lock().unwrap().get().unwrap();
        assert_eq!(config.embedded_port, Some(43210));
        assert_eq!(config.launcher_theme.as_deref(), Some("dark"));
        drop(config);
        store
            .lock()
            .unwrap()
            .save_embedded_port_if_absent(43211)
            .unwrap();
        assert_eq!(
            store.lock().unwrap().get().unwrap().embedded_port,
            Some(43210)
        );
    }

    /// `Config` does not deny unknown fields, so a file holding a key it lacks,
    /// such as the `collapsed_machines` list configs on disk may still carry,
    /// loads, and the next save writes only the fields `Config` has.
    #[test]
    fn a_config_holding_collapsed_machines_loads_and_saves_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"launcher_theme":"light","collapsed_machines":["local"]}"#,
        )
        .unwrap();
        let mut store = ConfigStore::at_path(path.clone());
        let cfg = store.get().expect("a config with collapsed_machines loads");
        assert_eq!(cfg.launcher_theme.as_deref(), Some("light"));
        store.save(&cfg).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["launcher_theme"], "light");
        assert!(saved.get("collapsed_machines").is_none(), "{saved}");
    }

    #[test]
    fn devserver_optional_fields_default() {
        // Only the connection essentials are required; script/label/
        // added_at/gateway selection default so a hand-written (or
        // pre-picker) config stays loadable.
        let raw = r#"{
            "id": "ds-1",
            "url": "http://127.0.0.1:8787"
        }"#;
        let ds: Devserver = serde_json::from_str(raw).expect("minimal load");
        assert_eq!(ds.id, "ds-1");
        assert_eq!(ds.url, "http://127.0.0.1:8787");
        assert_eq!(ds.script, "");
        assert_eq!(ds.label, "");
        assert_eq!(ds.token, "");
        assert_eq!(ds.added_at, 0);
        assert_eq!(ds.gateway_owner, None);
        assert_eq!(ds.gateway_devserver_id, None);
    }

    /// The config carries devserver bearer tokens and token-bearing URLs, so a
    /// save has to leave it owner-only, including over a file an older build
    /// created at the process umask.
    #[cfg(unix)]
    #[test]
    fn config_save_is_owner_only_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;

        fn mode_of(path: &std::path::Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop").join("config.json");
        let mut store = ConfigStore { path: path.clone() };
        let cfg = Config {
            launcher_theme: Some("dark".to_string()),
            ..Default::default()
        };

        store.save(&cfg).unwrap();

        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(store.get().unwrap().launcher_theme.as_deref(), Some("dark"));

        // atomic_write carries an existing file's mode across the rename, so a
        // config left world-readable by an older build is only narrowed if the
        // save chmods every time rather than on create.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        store.save(&cfg).unwrap();
        assert_eq!(mode_of(&path), 0o600);

        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "config.json")
            .collect();
        assert!(
            leftovers.is_empty(),
            "stray files beside the config: {leftovers:?}"
        );
    }

    /// The registry projects a stored `Devserver` to a wire `DevserverEntry`
    /// with the token elided and `has_token` reporting its presence; it never
    /// echoes the token value.
    #[test]
    fn registry_list_elides_token_reports_has_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(DevserverInput {
                url: None,
                host: "box.example.com".into(),
                port: 8787,
                label: Some("lab".into()),
                script: Some("ssh -L …".into()),
                token: Some("tok_secret".into()),
                clear_token: false,
                auto_hide_control: false,
            })
            .expect("add");
        assert!(added.has_token);
        assert_eq!(added.host, "box.example.com");
        assert_eq!(added.port, 8787);
        assert_eq!(added.library_id, None);
        let listed = reg.list();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].has_token);
        // The token value never appears on the wire entry (no field for it);
        // the on-disk config still holds it for the connect path.
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.devservers[0].token, "tok_secret");
    }

    /// A devserver URL that carries a `?t=` bearer is shown without it: the
    /// wire url never echoes the token, whatever the row was stored with.
    #[test]
    fn registry_entry_url_never_carries_the_bearer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(DevserverInput {
                url: Some("http://box.example.com:8787/?t=tok_in_url".into()),
                host: String::new(),
                port: 0,
                label: None,
                script: None,
                token: None,
                clear_token: false,
                auto_hide_control: false,
            })
            .expect("add");
        assert!(!added.url.contains("tok_in_url"), "{}", added.url);
        let listed = reg.list();
        assert!(!listed[0].url.contains("tok_in_url"), "{}", listed[0].url);
    }

    /// The wire `connected` flag the launcher reads
    /// (`GET /api/library/devservers` -> `list` -> `entry_from_devserver`)
    /// derives from the shared `DevserverConns` membership, so dropping the conn
    /// flips it false while the config row stays. This is the mechanism that
    /// guarantees the launcher never shows a dead devserver as connected.
    #[test]
    fn registry_list_connected_tracks_conns_membership() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let connecting = empty_connecting();
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&conns),
            Arc::clone(&connecting),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        // No live conn yet: disconnected.
        assert_eq!(reg.list()[0].status, DevserverStatus::Disconnected);
        connecting.lock().unwrap().insert(id.clone());
        assert_eq!(reg.list()[0].status, DevserverStatus::Connecting);
        // A live conn (what connect_devserver_impl sets on a successful dial).
        conns.set(
            id.clone(),
            crate::devserver::DevserverConn {
                host: "127.0.0.1".into(),
                port: 8787,
                token: "tok".into(),
                name: "box".into(),
                gateway: None,
            },
        );
        assert_eq!(reg.list()[0].status, DevserverStatus::Connected);
        connecting.lock().unwrap().remove(&id);
        // The control terminal dies -> the flip drops the conn -> the wire entry
        // flips to status:disconnected, but the persisted config row is untouched
        // (so a re-run/edit can reconnect it).
        conns.remove(&id);
        assert_eq!(reg.list()[0].status, DevserverStatus::Disconnected);
        assert_eq!(store.lock().unwrap().get().unwrap().devservers.len(), 1);
        // Sign-in waits are gateway-level: a persisted row never reports
        // pending_signin (the wire key stays, pinned false).
        assert!(!reg.list()[0].pending_signin);
    }

    /// A live connection whose window/color feed sockets have gone down (the
    /// post-sleep half-open zombie) reports Unreachable, not a green Connected
    /// the fresh-TCP poll would otherwise keep lit. Gated on a live conn: with no
    /// conn, a lingering flag still reads Disconnected.
    #[test]
    fn registry_status_unreachable_when_feed_down_but_conn_lives() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let feed = Arc::new(crate::DevserverFeed::default());
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&conns),
            empty_connecting(),
            Arc::clone(&feed),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        conns.set(
            id.clone(),
            crate::devserver::DevserverConn {
                host: "127.0.0.1".into(),
                port: 8787,
                token: "tok".into(),
                name: "box".into(),
                gateway: None,
            },
        );
        // A live conn with a healthy feed reads Connected.
        assert_eq!(reg.list()[0].status, DevserverStatus::Connected);
        // The feed watchdog marks the sockets unreachable while the conn record
        // survives -> Unreachable.
        assert!(feed.set_unreachable(&id, true));
        assert_eq!(reg.list()[0].status, DevserverStatus::Unreachable);
        // Recovery clears it -> back to Connected.
        assert!(feed.set_unreachable(&id, false));
        assert_eq!(reg.list()[0].status, DevserverStatus::Connected);
        // Unreachable is a sub-state of a live conn: drop the conn and even a
        // lingering flag reads Disconnected, not Unreachable.
        feed.set_unreachable(&id, true);
        conns.remove(&id);
        assert_eq!(reg.list()[0].status, DevserverStatus::Disconnected);
    }

    /// `update` with a blank/absent token keeps the stored one; a non-blank
    /// token replaces it; `clear_token` removes it. URL/label/script are
    /// full-replace.
    #[test]
    fn registry_update_keeps_replaces_and_clears_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                token: Some("tok_one".into()),
                ..Default::default()
            })
            .expect("add")
            .id;
        // Blank token + new url/label: token survives, the rest replace.
        let updated = reg
            .update(
                &id,
                DevserverInput {
                    host: "127.0.0.1".into(),
                    port: 9000,
                    label: Some("renamed".into()),
                    token: None,
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert_eq!(updated.host, "127.0.0.1");
        assert_eq!(updated.port, 9000);
        assert_eq!(updated.label, "renamed");
        assert!(updated.has_token);
        assert_eq!(
            store.lock().unwrap().get().unwrap().devservers[0].token,
            "tok_one"
        );
        // A non-blank token replaces it.
        reg.update(
            &id,
            DevserverInput {
                host: "127.0.0.1".into(),
                port: 9000,
                token: Some("tok_two".into()),
                ..Default::default()
            },
        )
        .expect("update")
        .expect("found");
        assert_eq!(
            store.lock().unwrap().get().unwrap().devservers[0].token,
            "tok_two"
        );
        // An explicit clear removes it.
        let cleared = reg
            .update(
                &id,
                DevserverInput {
                    host: "127.0.0.1".into(),
                    port: 9000,
                    clear_token: true,
                    ..Default::default()
                },
            )
            .expect("update")
            .expect("found");
        assert!(!cleared.has_token);
        assert_eq!(store.lock().unwrap().get().unwrap().devservers[0].token, "");
    }

    #[test]
    fn registry_update_and_remove_missing_id_signal_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let reg = DevserverConfigRegistry::new(
            store,
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let missing = reg
            .update(
                "nope",
                DevserverInput {
                    host: "127.0.0.1".into(),
                    port: 8787,
                    ..Default::default()
                },
            )
            .expect("update ok");
        assert!(missing.is_none());
        assert!(!reg.remove("nope").expect("remove ok"));
    }

    /// `remove` fires the teardown hook ONLY when a row was actually dropped,
    /// with that id -- so the HTTP DELETE reaps the live connection, and a
    /// missing-id remove (or a not-found) doesn't fire a spurious teardown.
    #[test]
    fn registry_remove_fires_hook_only_when_a_row_was_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let fired: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_cell: Arc<OnceLock<DevserverRemoveHook>> = Arc::new(OnceLock::new());
        let fired_for_hook = Arc::clone(&fired);
        hook_cell
            .set(Arc::new(move |id: &str| {
                fired_for_hook.lock().unwrap().push(id.to_string());
                tauri::async_runtime::spawn(async {})
            }))
            .ok();
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&hook_cell),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let id = reg
            .add(DevserverInput {
                host: "127.0.0.1".into(),
                port: 8787,
                ..Default::default()
            })
            .expect("add")
            .id;
        // Missing id: nothing dropped → hook must NOT fire.
        assert!(!reg.remove("nope").expect("remove ok"));
        assert!(fired.lock().unwrap().is_empty());
        // Real id: row dropped → hook fires once with that id.
        assert!(reg.remove(&id).expect("remove ok"));
        assert_eq!(fired.lock().unwrap().as_slice(), &[id]);
    }

    #[test]
    fn registry_add_rejects_an_empty_host() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let reg = DevserverConfigRegistry::new(
            store,
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        assert!(reg
            .add(DevserverInput {
                host: "".into(),
                port: 8787,
                ..Default::default()
            })
            .is_err());
    }

    // --- window geometry ---

    fn mon(x: i32, y: i32, w: u32, h: u32, scale: f64) -> MonitorDesc {
        // Work area = full bounds minus a 40px top bar, to exercise the clamp.
        MonitorDesc {
            x,
            y,
            w,
            h,
            work_x: x,
            work_y: y + 40,
            work_w: w,
            work_h: h - 40,
            scale,
        }
    }

    fn geom(sig: &str, x: i32, y: i32, w: u32, h: u32, saved_at: u64) -> WindowGeometry {
        WindowGeometry {
            monitor_sig: sig.to_string(),
            x,
            y,
            w,
            h,
            saved_at,
        }
    }

    #[test]
    fn signature_is_order_independent() {
        let a = mon(0, 0, 2560, 1440, 2.0);
        let b = mon(2560, 0, 1920, 1080, 1.0);
        assert_eq!(
            monitor_signature(&[a.clone(), b.clone()]),
            monitor_signature(&[b, a]),
        );
    }

    #[test]
    fn signature_encodes_count_and_scale() {
        let sig = monitor_signature(&[mon(0, 0, 1920, 1080, 1.5)]);
        assert!(sig.starts_with("1|"), "sig={sig}");
        assert!(sig.contains("1920x1080@1.50"), "sig={sig}");
        // A different scale under the same size is a DIFFERENT signature.
        assert_ne!(sig, monitor_signature(&[mon(0, 0, 1920, 1080, 2.0)]));
        // A different SIZE is a different signature.
        assert_ne!(sig, monitor_signature(&[mon(0, 0, 2560, 1440, 1.5)]));
    }

    #[test]
    fn signature_ignores_monitor_position() {
        // macOS re-origins monitor positions when the Main display / menu bar
        // moves; the same hardware must keep the same signature so a reopen
        // doesn't fall through. Only size + scale + count matter.
        let at_origin = monitor_signature(&[mon(0, 0, 3840, 2160, 2.0)]);
        let shifted = monitor_signature(&[mon(-1512, 982, 3840, 2160, 2.0)]);
        assert_eq!(at_origin, shifted);
    }

    #[test]
    fn signature_changes_with_monitor_count() {
        let one = monitor_signature(&[mon(0, 0, 1920, 1080, 1.0)]);
        let two = monitor_signature(&[mon(0, 0, 1920, 1080, 1.0), mon(1920, 0, 1920, 1080, 1.0)]);
        assert_ne!(one, two);
    }

    #[test]
    fn push_geometry_inserts_and_dedupes_by_signature() {
        let mut cfg = Config::default();
        push_window_geometry(&mut cfg, "w1", geom("sigA", 10, 20, 800, 600, 100));
        // Same window + same signature: replaces, not appends; stays length 1.
        push_window_geometry(&mut cfg, "w1", geom("sigA", 30, 40, 900, 700, 200));
        assert_eq!(cfg.window_geometry.len(), 1);
        assert_eq!(cfg.window_geometry[0].geometries.len(), 1);
        assert_eq!(cfg.window_geometry[0].geometries[0].x, 30);
        assert_eq!(cfg.window_geometry[0].geometries[0].w, 900);
        assert_eq!(cfg.window_geometry[0].saved_at, 200);
    }

    #[test]
    fn push_geometry_keeps_per_signature_lru_capped_newest_first() {
        let mut cfg = Config::default();
        for i in 0..(MAX_WINDOW_GEOMETRIES as i32 + 3) {
            let sig = format!("sig{i}");
            push_window_geometry(&mut cfg, "w1", geom(&sig, i, i, 800, 600, 100 + i as u64));
        }
        assert_eq!(cfg.window_geometry.len(), 1);
        assert_eq!(
            cfg.window_geometry[0].geometries.len(),
            MAX_WINDOW_GEOMETRIES
        );
        let newest = format!("sig{}", MAX_WINDOW_GEOMETRIES as i32 + 2);
        assert_eq!(cfg.window_geometry[0].geometries[0].monitor_sig, newest);
    }

    #[test]
    fn push_geometry_caps_records_and_moves_touched_to_front() {
        let mut cfg = Config::default();
        for i in 0..(MAX_WINDOW_GEOMETRY_RECORDS + 3) {
            let label = format!("w{i}");
            push_window_geometry(&mut cfg, &label, geom("s", 0, 0, 1, 1, 100 + i as u64));
        }
        // Capped at MAX_WINDOW_GEOMETRY_RECORDS windows; newest label at the front, the
        // three oldest evicted.
        assert_eq!(cfg.window_geometry.len(), MAX_WINDOW_GEOMETRY_RECORDS);
        let newest = format!("w{}", MAX_WINDOW_GEOMETRY_RECORDS + 2);
        assert_eq!(cfg.window_geometry[0].window_label, newest);
        assert!(!cfg.window_geometry.iter().any(|r| r.window_label == "w0"));
        // Re-touching a surviving window moves its record to the front.
        let survivor = format!("w{}", MAX_WINDOW_GEOMETRY_RECORDS);
        push_window_geometry(&mut cfg, &survivor, geom("s", 5, 5, 1, 1, 999));
        assert_eq!(cfg.window_geometry[0].window_label, survivor);
        assert_eq!(cfg.window_geometry.len(), MAX_WINDOW_GEOMETRY_RECORDS);
    }

    #[test]
    fn lookup_geometry_exact_on_signature_match() {
        let mut cfg = Config::default();
        push_window_geometry(&mut cfg, "w1", geom("sigA", 10, 20, 800, 600, 100));
        match lookup_window_geometry(&cfg, "w1", "sigA") {
            Some(GeometryMatch::Exact(g)) => assert_eq!((g.x, g.y, g.w, g.h), (10, 20, 800, 600)),
            other => panic!("expected Exact, got {other:?}"),
        }
    }

    #[test]
    fn lookup_geometry_fallback_on_signature_mismatch() {
        let mut cfg = Config::default();
        push_window_geometry(&mut cfg, "w1", geom("sigA", 10, 20, 800, 600, 100));
        match lookup_window_geometry(&cfg, "w1", "sigOTHER") {
            // Fallback still carries the full stored rect; the apply path
            // preserves the position, clamped to its monitor.
            Some(GeometryMatch::Fallback(g)) => {
                assert_eq!((g.x, g.y, g.w, g.h), (10, 20, 800, 600))
            }
            other => panic!("expected Fallback, got {other:?}"),
        }
    }

    #[test]
    fn lookup_geometry_none_when_label_absent() {
        let cfg = Config::default();
        assert!(lookup_window_geometry(&cfg, "missing", "sigA").is_none());
    }

    #[test]
    fn geometry_flip_layout_and_back_restores_each_signature() {
        // The dual-monitor flip guardrail: capture under A, then under B, then
        // flip back to A -> A's own geometry is still remembered (Exact), not
        // overwritten by B.
        let mut cfg = Config::default();
        push_window_geometry(
            &mut cfg,
            "lib-ab::w-1",
            geom("sigA", 100, 100, 1200, 800, 100),
        );
        push_window_geometry(&mut cfg, "lib-ab::w-1", geom("sigB", 50, 50, 900, 700, 200));
        match lookup_window_geometry(&cfg, "lib-ab::w-1", "sigA") {
            Some(GeometryMatch::Exact(g)) => {
                assert_eq!((g.x, g.y, g.w, g.h), (100, 100, 1200, 800))
            }
            other => panic!("flip-back to A: expected Exact A, got {other:?}"),
        }
        match lookup_window_geometry(&cfg, "lib-ab::w-1", "sigB") {
            Some(GeometryMatch::Exact(g)) => assert_eq!((g.x, g.y, g.w, g.h), (50, 50, 900, 700)),
            other => panic!("on B: expected Exact B, got {other:?}"),
        }
    }

    #[test]
    fn monitor_for_rect_picks_the_containing_monitor() {
        // External (LG 4K) as the main display at origin, laptop BELOW it (the
        // host's layout). A window stored on the laptop maps to the laptop, not
        // the external -- so the restore clamps to the laptop's work area.
        let external = mon(0, 0, 3840, 2160, 2.0);
        let laptop = mon(0, 2160, 3024, 1964, 2.0);
        let mons = [external, laptop];
        assert_eq!(monitor_for_rect(&mons, 200, 2300, 1200, 800), Some(1));
        assert_eq!(monitor_for_rect(&mons, 200, 200, 1200, 800), Some(0));
    }

    #[test]
    fn monitor_for_rect_uses_max_overlap_and_none_when_offscreen() {
        let mons = [mon(0, 0, 1920, 1080, 1.0), mon(1920, 0, 1920, 1080, 1.0)];
        // Straddling the seam but mostly on the right monitor -> index 1.
        assert_eq!(monitor_for_rect(&mons, 1800, 100, 1000, 700), Some(1));
        // Entirely off every screen -> None (caller falls back to union box).
        assert_eq!(monitor_for_rect(&mons, 9000, 9000, 400, 300), None);
    }

    #[test]
    fn to_points_divides_bounds_by_scale() {
        // A 2x monitor's physical bounds halve to points; scale is preserved.
        let p = to_points(&mon(0, 0, 3024, 1964, 2.0));
        assert_eq!((p.x, p.y, p.w, p.h), (0, 0, 1512, 982));
        // mon() carves a 40px physical top bar; it halves to 20 points.
        assert_eq!((p.work_x, p.work_y, p.work_w, p.work_h), (0, 20, 1512, 962));
        assert_eq!(p.scale, 2.0);
        // A 1x monitor is unchanged.
        let m1 = mon(1512, 0, 1920, 1080, 1.0);
        assert_eq!(to_points(&m1), m1);
        // scale 0 guards to 1.0 so there is no divide-by-zero.
        assert_eq!(to_points(&mon(0, 0, 100, 100, 0.0)).w, 100);
    }

    #[test]
    fn monitor_for_rect_in_points_picks_the_external_where_physical_ties() {
        // 2x built-in main at the origin, 1x external to its right. tao reports
        // monitor bounds as points times the monitor's own scale, so the external's
        // origin (1512x1) lands inside the main's doubled extent (1512x2 = 3024): a
        // window on the external overlaps BOTH monitors' physical bounds equally, so
        // monitor_for_rect ties to the first-enumerated (the main). Converting to
        // points tiles the monitors and identifies the external cleanly.
        let mons = [mon(0, 0, 3024, 1964, 2.0), mon(1512, 0, 1920, 1080, 1.0)];
        let (wx, wy, ww, wh) = (1900, 200, 800, 600);
        // Physical space misattributes the external window to the main (index 0).
        assert_eq!(monitor_for_rect(&mons, wx, wy, ww, wh), Some(0));
        // Points space picks the external (index 1).
        let pmons: Vec<_> = mons.iter().map(to_points).collect();
        assert_eq!(monitor_for_rect(&pmons, wx, wy, ww, wh), Some(1));
    }

    #[test]
    fn work_area_bbox_excludes_the_menu_bar() {
        // mon() carves a 40px top bar out of the work area.
        let m = mon(0, 0, 3840, 2160, 2.0);
        assert_eq!(work_area_bbox(&m), (0, 40, 3840, 2160));
    }

    #[test]
    fn clamp_to_actual_monitor_preserves_position_on_a_secondary() {
        // A window stored on the BELOW laptop stays on the laptop at its stored
        // position (it is within that monitor's work area), not centered or
        // pulled to the primary external display.
        let external = mon(0, 0, 3840, 2160, 2.0);
        let laptop = mon(0, 2160, 3024, 1964, 2.0); // work y[2200,4124]
        let mons = [external, laptop];
        let idx = monitor_for_rect(&mons, 300, 2400, 1200, 800).unwrap();
        let (x, y, w, h) = clamp_rect_to_bbox(300, 2400, 1200, 800, work_area_bbox(&mons[idx]));
        assert_eq!((x, y, w, h), (300, 2400, 1200, 800));
    }

    #[test]
    fn clamp_rect_leaves_onscreen_rect_unchanged() {
        let bbox = union_work_bbox(&[mon(0, 0, 2560, 1440, 2.0)]).unwrap();
        assert_eq!(
            clamp_rect_to_bbox(100, 100, 1200, 800, bbox),
            (100, 100, 1200, 800)
        );
    }

    #[test]
    fn clamp_rect_pulls_offscreen_rect_back() {
        // work area: x[0,2560], y[40,1440]
        let bbox = union_work_bbox(&[mon(0, 0, 2560, 1440, 2.0)]).unwrap();
        // Bottom-right overflow: top-left pulled so the 1200x800 window fits.
        assert_eq!(
            clamp_rect_to_bbox(9000, 9000, 1200, 800, bbox),
            (1360, 640, 1200, 800)
        );
        // Negative origin pulled to the work-area min (x=0, y=40).
        let (x, y, _, _) = clamp_rect_to_bbox(-500, -500, 1200, 800, bbox);
        assert_eq!((x, y), (0, 40));
    }

    #[test]
    fn clamp_rect_shrinks_window_larger_than_desktop() {
        let bbox = union_work_bbox(&[mon(0, 0, 1280, 800, 1.0)]).unwrap(); // work 1280x760
        assert_eq!(
            clamp_rect_to_bbox(0, 40, 4000, 4000, bbox),
            (0, 40, 1280, 760)
        );
    }

    #[test]
    fn clamp_rect_keeps_window_on_second_monitor() {
        // Two side-by-side monitors; a window on the right one stays put.
        let bbox =
            union_work_bbox(&[mon(0, 0, 1920, 1080, 1.0), mon(1920, 0, 1920, 1080, 1.0)]).unwrap(); // x[0,3840], y[40,1080]
        assert_eq!(
            clamp_rect_to_bbox(2000, 100, 1000, 700, bbox),
            (2000, 100, 1000, 700)
        );
    }

    #[test]
    fn union_work_bbox_none_for_empty() {
        assert!(union_work_bbox(&[]).is_none());
    }

    #[test]
    fn config_loads_without_window_geometry_field() {
        // A config.json predating window geometry must still load: serde reads
        // the missing key as the empty set, so the load never fails and drops
        // the rest of the config.
        let raw = r#"{}"#;
        let cfg: Config = serde_json::from_str(raw).expect("load without window_geometry");
        assert!(cfg.window_geometry.is_empty());
    }

    #[test]
    fn window_geometry_round_trips() {
        let mut cfg = Config::default();
        push_window_geometry(
            &mut cfg,
            "lib-ab::w-1",
            geom("sigA", 100, 100, 1200, 800, 100),
        );
        push_window_geometry(&mut cfg, "lib-ab::w-1", geom("sigB", 50, 50, 900, 700, 200));
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: Config = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.window_geometry.len(), 1);
        let rec = &back.window_geometry[0];
        assert_eq!(rec.window_label, "lib-ab::w-1");
        assert_eq!(rec.geometries.len(), 2);
        // Newest (sigB) first.
        assert_eq!(rec.geometries[0].monitor_sig, "sigB");
        assert_eq!(rec.geometries[1].monitor_sig, "sigA");
    }

    fn legacy_gateway_row(id: &str, url: &str, label: &str) -> Devserver {
        Devserver {
            id: id.to_string(),
            url: url.to_string(),
            script: String::new(),
            label: label.to_string(),
            token: String::new(),
            added_at: 42,
            auto_hide_control: false,
            gateway_owner: Some("alice".to_string()),
            gateway_devserver_id: Some("d".repeat(64)),
        }
    }

    fn plain_row(id: &str, url: &str) -> Devserver {
        Devserver {
            id: id.to_string(),
            url: url.to_string(),
            script: String::new(),
            label: String::new(),
            token: String::new(),
            added_at: 7,
            auto_hide_control: false,
            gateway_owner: None,
            gateway_devserver_id: None,
        }
    }

    #[test]
    fn config_loads_without_gateways_field() {
        // A config.json predating gateways must still load: serde reads the
        // missing key as the empty vec.
        let raw = r#"{ "devservers": [] }"#;
        let cfg: Config = serde_json::from_str(raw).expect("load without gateways");
        assert!(cfg.gateways.is_empty());
    }

    #[test]
    fn a_missing_config_is_the_empty_objects_config() {
        // The default stands in for a missing config.json and must agree with
        // a file that predates a field: both read every serde default.
        let fresh = Config::default();
        assert!(fresh.titlebar_tabs, "the title bar tabs are on by default");
        let empty: Config = serde_json::from_str("{}").expect("an empty object is a config");
        assert_eq!(
            serde_json::to_value(&fresh).unwrap(),
            serde_json::to_value(&empty).unwrap()
        );
        let off: Config = serde_json::from_str(r#"{"titlebar_tabs":false}"#).unwrap();
        assert!(
            !off.titlebar_tabs,
            "a stored false keeps the normal title bar"
        );
    }

    #[test]
    fn gateway_enabled_defaults_true() {
        // A hand-edited row without the field behaves like a fresh add.
        let raw = r#"{ "id": "gw-00000000", "url": "https://gw.chan.app" }"#;
        let gw: Gateway = serde_json::from_str(raw).expect("gateway row");
        assert!(gw.enabled);
        assert!(gw.label.is_empty());
    }

    #[test]
    fn migration_converts_legacy_rows_and_keeps_plain_ones() {
        let mut cfg = Config {
            devservers: vec![
                legacy_gateway_row("ds1", "https://GW.chan.app/consent?x=1", "work"),
                plain_row("ds2", "http://box.example.com:8787"),
            ],
            ..Default::default()
        };
        let outcome = split_legacy_gateway_rows(&mut cfg);
        // The legacy row became a gateway: origin-normalized URL (host
        // lowercased, path/query dropped), label + added_at carried, enabled.
        assert_eq!(cfg.gateways.len(), 1);
        let gw = &cfg.gateways[0];
        assert_eq!(gw.url, "https://gw.chan.app");
        assert_eq!(gw.label, "work");
        assert_eq!(gw.added_at, 42);
        assert!(gw.enabled);
        // The plain row stayed; the legacy row is gone.
        assert_eq!(cfg.devservers.len(), 1);
        assert_eq!(cfg.devservers[0].id, "ds2");
        assert_eq!(outcome.created.len(), 1);
        assert_eq!(outcome.converted_rows, 1);
        assert!(outcome.changed());
    }

    #[test]
    fn migration_merges_same_origin_rows_and_existing_gateways() {
        let mut cfg = Config {
            devservers: vec![
                legacy_gateway_row("ds1", "https://gw.chan.app/a", ""),
                legacy_gateway_row("ds2", "https://gw.chan.app/b", "named"),
                legacy_gateway_row("ds3", "https://other.example", "elsewhere"),
            ],
            gateways: vec![Gateway {
                id: "gw-11111111".to_string(),
                url: "https://other.example".to_string(),
                label: String::new(),
                enabled: true,
                added_at: 1,
                native_trust: Vec::new(),
                wireguard: None,
                wireguard_public_key: None,
                wireguard_enrolled_key: None,
                wireguard_enrollment: None,
                wireguard_cleanup: None,
                wireguard_hosts: Vec::new(),
            }],
            ..Default::default()
        };
        let outcome = split_legacy_gateway_rows(&mut cfg);
        // Two same-origin rows collapse into ONE new gateway; the first
        // non-empty label wins. The third row merges into the pre-existing
        // entry (filling its empty label) instead of duplicating it.
        assert_eq!(cfg.gateways.len(), 2);
        assert_eq!(cfg.gateways[0].url, "https://other.example");
        assert_eq!(cfg.gateways[0].label, "elsewhere");
        assert_eq!(cfg.gateways[1].url, "https://gw.chan.app");
        assert_eq!(cfg.gateways[1].label, "named");
        assert!(cfg.devservers.is_empty());
        assert_eq!(outcome.created.len(), 1);
        assert_eq!(outcome.converted_rows, 3);
    }

    #[test]
    fn migration_keeps_unparseable_rows_as_plain_devservers() {
        // Losing the row would lose user data; clearing the markers keeps it
        // usable as a plain devserver and stops the migration re-visiting it.
        let mut cfg = Config {
            devservers: vec![legacy_gateway_row("ds1", "not a url", "broken")],
            ..Default::default()
        };
        let outcome = split_legacy_gateway_rows(&mut cfg);
        assert!(cfg.gateways.is_empty());
        assert_eq!(cfg.devservers.len(), 1);
        assert_eq!(cfg.devservers[0].gateway_owner, None);
        assert_eq!(cfg.devservers[0].gateway_devserver_id, None);
        // Clearing alone still counts as a change: the driver must persist
        // it or every startup re-visits the row.
        assert_eq!(outcome.converted_rows, 0);
        assert_eq!(outcome.cleared_marker_rows, 1);
        assert!(outcome.changed());
    }

    #[test]
    fn migration_driver_persists_marker_clearing_alone() {
        // An unparseable legacy row is the ONLY change: the cleared
        // markers must reach disk, making the second run a no-op.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        {
            let mut guard = store.lock().unwrap();
            let cfg = Config {
                devservers: vec![legacy_gateway_row("ds1", "not a url", "broken")],
                ..Default::default()
            };
            guard.save(&cfg).unwrap();
        }
        let first = migrate_legacy_gateway_rows(&store).unwrap();
        assert!(first.changed());
        let persisted = store.lock().unwrap().get().unwrap();
        assert_eq!(persisted.devservers[0].gateway_owner, None);
        assert_eq!(persisted.devservers[0].gateway_devserver_id, None);
        let second = migrate_legacy_gateway_rows(&store).unwrap();
        assert!(!second.changed(), "second run re-visits nothing");
    }

    #[test]
    fn migration_driver_persists_once_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        {
            let mut guard = store.lock().unwrap();
            let cfg = Config {
                devservers: vec![legacy_gateway_row("ds1", "https://gw.chan.app", "")],
                ..Default::default()
            };
            guard.save(&cfg).unwrap();
        }
        let first = migrate_legacy_gateway_rows(&store).unwrap();
        assert!(first.changed());
        let after_first = store.lock().unwrap().get().unwrap();
        assert_eq!(after_first.gateways.len(), 1);
        assert!(after_first.devservers.is_empty());
        // A second run converts nothing and leaves the file as-is.
        let second = migrate_legacy_gateway_rows(&store).unwrap();
        assert!(!second.changed());
        assert_eq!(
            serde_json::to_value(store.lock().unwrap().get().unwrap()).unwrap(),
            serde_json::to_value(&after_first).unwrap()
        );
    }

    fn test_discovery() -> crate::devserver::GatewayDiscovery {
        crate::devserver::GatewayDiscovery {
            kind: "chan-gateway".into(),
            api_version: 1,
            identity_origin: "https://gw.chan.app".into(),
            desktop_authorize_url: "https://gw.chan.app/desktop/authorize".into(),
            desktop_entry_url: "https://gw.chan.app/desktop/v1/devserver/entry".into(),
            devserver_proxy_origin: "https://proxy.chan.app".into(),
            devserver_proxy_host_depth: 2,
            roster_url: Some("https://gw.chan.app/desktop/v1/devservers".into()),
            wireguard: None,
        }
    }

    fn roster_row(
        owner: &str,
        id: &str,
        label: &str,
        shared: bool,
    ) -> crate::gateway::RosterDevserver {
        crate::gateway::RosterDevserver {
            owner_user_id: if owner == "alice" {
                uuid::Uuid::from_u128(1)
            } else {
                uuid::Uuid::from_u128(2)
            },
            owner: owner.to_string(),
            devserver_id: id.to_string(),
            label: label.to_string(),
            online: true,
            shared,
            proxy_origin: Some("https://p1.proxy.chan.app".to_string()),
        }
    }

    fn registry_with_gateway_roster() -> (tempfile::TempDir, DevserverConfigRegistry) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        {
            let mut guard = store.lock().unwrap();
            let cfg = Config {
                devservers: vec![plain_row("ds1", "http://box.example.com:8787")],
                gateways: vec![Gateway {
                    id: "gw-1a2b3c4d".to_string(),
                    url: "https://gw.chan.app".to_string(),
                    label: "work".to_string(),
                    enabled: true,
                    added_at: 1,
                    native_trust: Vec::new(),
                    wireguard: None,
                    wireguard_public_key: None,
                    wireguard_enrolled_key: None,
                    wireguard_enrollment: None,
                    wireguard_cleanup: None,
                    wireguard_hosts: Vec::new(),
                }],
                ..Default::default()
            };
            guard.save(&cfg).unwrap();
        }
        let manager = Arc::new(crate::gateway::GatewayManager::default());
        manager.seed_test_runtime(
            "gw-1a2b3c4d",
            test_discovery(),
            vec![
                roster_row("alice", &"a".repeat(64), "laptop", false),
                roster_row("bob", &"b".repeat(64), "shared-box", true),
            ],
        );
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::devserver::DevserverConns::default()),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            manager,
        );
        (dir, reg)
    }

    #[test]
    fn list_appends_synthesized_gateway_rows() {
        let (_dir, reg) = registry_with_gateway_roster();
        let rows = reg.list();
        assert_eq!(rows.len(), 3, "one plain + two synthesized");
        assert_eq!(rows[0].id, "ds1");
        assert_eq!(rows[0].gateway_id, None);

        let own = &rows[1];
        assert_eq!(own.id, format!("gw:1a2b3c4d:alice:{}", "a".repeat(64)));
        assert_eq!(own.gateway_id.as_deref(), Some("gw-1a2b3c4d"));
        assert_eq!(own.gateway_url, "https://gw.chan.app");
        assert!(!own.shared);
        assert!(!own.native_trust_required);
        assert_eq!(own.label, "laptop");
        assert_eq!(own.status, DevserverStatus::Disconnected);
        assert!(!own.has_token);
        assert!(own.script.is_empty());
        assert_eq!(own.host, "gw.chan.app");

        let shared = &rows[2];
        assert_eq!(shared.id, format!("gw:1a2b3c4d:bob:{}", "b".repeat(64)));
        assert!(shared.shared);
        assert!(shared.native_trust_required);

        // Trust is the exact full tuple under this gateway. Once persisted it
        // survives a fresh config read and only that shared row flips.
        assert!(set_native_trust(
            &reg.store,
            "gw-1a2b3c4d",
            uuid::Uuid::from_u128(2),
            "bob",
            &"b".repeat(64),
            true,
        )
        .unwrap());
        assert!(
            !set_native_trust(
                &reg.store,
                "gw-1a2b3c4d",
                uuid::Uuid::from_u128(2),
                "bob",
                &"b".repeat(64),
                true,
            )
            .unwrap(),
            "re-grant is idempotent"
        );
        let trusted = reg.list();
        assert!(!trusted[1].native_trust_required);
        assert!(!trusted[2].native_trust_required);
        assert_eq!(
            reg.store.lock().unwrap().get().unwrap().gateways[0]
                .native_trust
                .len(),
            1,
            "idempotent grant persists one exact record"
        );

        // Deterministic across calls while nothing changes.
        assert_eq!(reg.list(), trusted);
        assert!(set_native_trust(
            &reg.store,
            "gw-1a2b3c4d",
            uuid::Uuid::from_u128(2),
            "bob",
            &"b".repeat(64),
            false,
        )
        .unwrap());
        assert!(reg.list()[2].native_trust_required);
    }

    /// A window snapshot whose reading has one answered ping.
    fn answered_snapshot() -> Arc<Mutex<crate::window_watcher_wiring::DevserverWindowSnapshot>> {
        use crate::connection_health::{Clock, SystemClock};
        let mut snapshot = crate::window_watcher_wiring::DevserverWindowSnapshot::default();
        let now = SystemClock.now();
        snapshot.health.opened(now);
        snapshot.health.ping_sent(now);
        snapshot.health.set_arrived(now);
        snapshot
            .health
            .pong(now.plus(std::time::Duration::from_millis(30)));
        Arc::new(Mutex::new(snapshot))
    }

    /// Both row builders carry the connection health of a connection the
    /// desktop holds, read from its window feed, and none for a row whose
    /// connection it does not hold, whatever reading is still registered.
    #[test]
    fn both_row_builders_carry_the_reading_of_a_held_connection() {
        let (_dir, reg) = registry_with_gateway_roster();
        let rows = reg.list();
        let (plain, rostered) = (rows[0].id.clone(), rows[1].id.clone());
        assert!(rows.iter().all(|row| row.connection_health.is_none()));
        for id in [&plain, &rostered] {
            reg.feed.register_windows(id.clone(), answered_snapshot());
        }
        assert!(
            reg.list().iter().all(|row| row.connection_health.is_none()),
            "a reading showed for a connection the desktop does not hold"
        );
        for id in [&plain, &rostered] {
            reg.conns.set(
                id.clone(),
                crate::devserver::DevserverConn {
                    host: "127.0.0.1".into(),
                    port: 8787,
                    token: "tok".into(),
                    name: "box".into(),
                    gateway: None,
                },
            );
        }
        let rows = reg.list();
        for row in &rows[..2] {
            let health = row
                .connection_health
                .as_ref()
                .unwrap_or_else(|| panic!("row {} carries no reading", row.id));
            assert_eq!(
                health.face,
                chan_server::ConnectionFace::Healthy,
                "{}",
                row.id
            );
            assert_eq!(health.rtt_ms, Some(30), "{}", row.id);
        }
        assert_eq!(
            rows[2].connection_health, None,
            "a rostered row with no connection carries a reading"
        );
        reg.conns.remove(&plain);
        assert_eq!(reg.list()[0].connection_health, None);
    }

    /// Both row builders say when the feed hides the rows of a connection
    /// the desktop holds, and neither does for a down mark on a connection
    /// it does not hold.
    #[test]
    fn both_row_builders_say_when_a_held_connections_rows_are_hidden() {
        let (_dir, reg) = registry_with_gateway_roster();
        let rows = reg.list();
        let (plain, rostered, answering) =
            (rows[0].id.clone(), rows[1].id.clone(), rows[2].id.clone());
        assert!(rows.iter().all(|row| !row.rows_hidden));
        for id in [&plain, &rostered] {
            assert!(reg.feed.set_down(id, true));
        }
        assert!(
            reg.list().iter().all(|row| !row.rows_hidden),
            "rows read hidden for a connection the desktop does not hold"
        );
        for id in [&plain, &rostered, &answering] {
            reg.conns.set(
                id.clone(),
                crate::devserver::DevserverConn {
                    host: "127.0.0.1".into(),
                    port: 8787,
                    token: "tok".into(),
                    name: "box".into(),
                    gateway: None,
                },
            );
        }
        let rows = reg.list();
        assert!(rows[0].rows_hidden, "the configured row");
        assert!(rows[1].rows_hidden, "the rostered row");
        assert!(!rows[2].rows_hidden, "a held connection that is not down");
        assert!(reg.feed.set_down(&plain, false));
        assert!(!reg.list()[0].rows_hidden);
        reg.conns.remove(&rostered);
        assert!(!reg.list()[1].rows_hidden);
    }

    #[test]
    fn synthesized_status_maps_conn_and_roster_online_three_ways() {
        // conn live -> Connected; no conn + online -> Disconnected; no conn
        // + offline -> Unreachable (the lost dot as a pre-connect signal).
        // Gateway-level trouble never reaches row status.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        {
            let cfg = Config {
                gateways: vec![Gateway {
                    id: "gw-1a2b3c4d".to_string(),
                    url: "https://gw.chan.app".to_string(),
                    label: String::new(),
                    enabled: true,
                    added_at: 1,
                    native_trust: Vec::new(),
                    wireguard: None,
                    wireguard_public_key: None,
                    wireguard_enrolled_key: None,
                    wireguard_enrollment: None,
                    wireguard_cleanup: None,
                    wireguard_hosts: Vec::new(),
                }],
                ..Default::default()
            };
            store.lock().unwrap().save(&cfg).unwrap();
        }
        let manager = Arc::new(crate::gateway::GatewayManager::default());
        let mut offline = roster_row("alice", &"b".repeat(64), "dark-box", false);
        offline.online = false;
        manager.seed_test_runtime(
            "gw-1a2b3c4d",
            test_discovery(),
            vec![
                roster_row("alice", &"a".repeat(64), "laptop", false),
                offline,
            ],
        );
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let reg = DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&conns),
            empty_connecting(),
            Arc::new(crate::DevserverFeed::default()),
            manager,
        );
        let rows = reg.list();
        assert_eq!(
            rows[0].status,
            DevserverStatus::Disconnected,
            "online, no conn"
        );
        assert_eq!(
            rows[1].status,
            DevserverStatus::Unreachable,
            "offline, no conn"
        );
        // A live conn wins over the roster bit.
        conns.set(
            rows[0].id.clone(),
            crate::devserver::DevserverConn {
                host: "alice--aaaaaaaaaaaa.p1.proxy.chan.app".to_string(),
                port: 443,
                token: String::new(),
                name: "laptop".to_string(),
                gateway: None,
            },
        );
        assert_eq!(
            reg.list()[0].status,
            DevserverStatus::Connected,
            "conn live"
        );
    }

    #[test]
    fn update_and_remove_answer_missing_for_synthesized_ids() {
        // Synthesized rows carry no local config: the route layer must 404
        // mutations, which the registry signals out-of-band.
        let (_dir, reg) = registry_with_gateway_roster();
        let synth = format!("gw:1a2b3c4d:alice:{}", "a".repeat(64));
        let update = reg.update(
            &synth,
            DevserverInput {
                url: None,
                host: "box.example.com".into(),
                port: 8787,
                label: None,
                script: None,
                token: None,
                clear_token: false,
                auto_hide_control: false,
            },
        );
        assert_eq!(update, Ok(None));
        assert_eq!(reg.remove(&synth), Ok(false));
        // And the synthesized rows are untouched by the attempts.
        assert_eq!(reg.list().len(), 3);
    }

    #[test]
    fn convert_handoff_row_becomes_or_merges_into_a_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        {
            let cfg = Config {
                devservers: vec![
                    plain_row("ds1", "https://gw.example.com/some/path"),
                    plain_row("ds2", "https://gw.chan.app"),
                    plain_row("ds3", "not a url"),
                ],
                gateways: vec![Gateway {
                    id: "gw-11111111".to_string(),
                    url: "https://gw.chan.app".to_string(),
                    label: String::new(),
                    enabled: true,
                    added_at: 1,
                    native_trust: Vec::new(),
                    wireguard: None,
                    wireguard_public_key: None,
                    wireguard_enrolled_key: None,
                    wireguard_enrollment: None,
                    wireguard_cleanup: None,
                    wireguard_hosts: Vec::new(),
                }],
                ..Default::default()
            };
            store.lock().unwrap().save(&cfg).unwrap();
        }
        // A fresh origin becomes a new gateway; the row is gone.
        let gw = convert_devserver_row_to_gateway(&store, "ds1")
            .expect("convert")
            .expect("row existed");
        assert_eq!(gw.url, "https://gw.example.com");
        assert!(gw.enabled);
        let cfg = store.lock().unwrap().get().unwrap();
        assert!(!cfg.devservers.iter().any(|d| d.id == "ds1"));
        assert_eq!(cfg.gateways.len(), 2);
        // A known origin merges into the existing entry (no duplicate).
        let gw = convert_devserver_row_to_gateway(&store, "ds2")
            .expect("convert")
            .expect("row existed");
        assert_eq!(gw.id, "gw-11111111");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways.len(), 2);
        // Unknown id (removed meanwhile): None, nothing changes.
        assert_eq!(convert_devserver_row_to_gateway(&store, "ghost"), Ok(None));
        // An unparseable row URL errors and the config stays untouched.
        assert!(convert_devserver_row_to_gateway(&store, "ds3").is_err());
        let cfg = store.lock().unwrap().get().unwrap();
        assert!(cfg.devservers.iter().any(|d| d.id == "ds3"));
    }

    #[test]
    fn gateway_registry_add_normalizes_dedups_and_mints_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(GatewayInput {
                url: "https://GW.chan.app/consent?pick=1".to_string(),
                label: Some("  work  ".to_string()),
                wireguard: None,
            })
            .expect("add");
        assert_eq!(added.url, "https://gw.chan.app");
        assert_eq!(added.label, "work");
        assert!(added.enabled);
        assert_eq!(added.status, GatewayStatus::Disconnected);
        // The minted id is gw- + 8 lowercase hex (the synthesized-row id
        // charset depends on it).
        let hex = added.id.strip_prefix("gw-").expect("gw- prefix");
        assert_eq!(hex.len(), 8);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // Same origin (different noise) is a dup.
        let err = reg
            .add(GatewayInput {
                url: "https://gw.chan.app/other".to_string(),
                label: None,
                wireguard: None,
            })
            .expect_err("dup origin");
        assert!(err.contains("already configured"), "{err}");
        // Non-http(s) is rejected.
        assert!(reg
            .add(GatewayInput {
                url: "ftp://gw.chan.app".to_string(),
                label: None,
                wireguard: None,
            })
            .is_err());
        assert_eq!(reg.list().len(), 1);
    }

    #[test]
    fn gateway_registry_update_renames_and_keeps_the_url_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let added = reg
            .add(GatewayInput {
                url: "https://gw.chan.app".to_string(),
                label: Some("work".to_string()),
                wireguard: None,
            })
            .expect("add");
        // Rename: label is full-replace (trimmed), echoing the stored URL back
        // is fine, and the new label persists in the config store.
        let updated = reg
            .update(
                &added.id,
                GatewayInput {
                    url: "https://gw.chan.app".to_string(),
                    label: Some("  prod  ".to_string()),
                    wireguard: None,
                },
            )
            .expect("update")
            .expect("row exists");
        assert_eq!(updated.id, added.id);
        assert_eq!(updated.url, "https://gw.chan.app");
        assert_eq!(updated.label, "prod");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].label, "prod");
        // An empty url means keep; an absent label clears (the badge derives
        // from the URL host again).
        let cleared = reg
            .update(
                &added.id,
                GatewayInput {
                    url: String::new(),
                    label: None,
                    wireguard: None,
                },
            )
            .expect("update")
            .expect("row exists");
        assert_eq!(cleared.url, "https://gw.chan.app");
        assert_eq!(cleared.label, "");
        // A different origin is refused: the URL is identity (remove + re-add
        // is the origin-change path) and the stored row stays untouched.
        let err = reg
            .update(
                &added.id,
                GatewayInput {
                    url: "https://other.example".to_string(),
                    label: Some("x".to_string()),
                    wireguard: None,
                },
            )
            .expect_err("url change refused");
        assert!(err.contains("immutable"), "{err}");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].url, "https://gw.chan.app");
        assert_eq!(cfg.gateways[0].label, "");
        // Same origin with URL noise still counts as a match (normalized).
        assert!(reg
            .update(
                &added.id,
                GatewayInput {
                    url: "https://GW.chan.app/consent?pick=1".to_string(),
                    label: Some("noisy".to_string()),
                    wireguard: None,
                },
            )
            .expect("update")
            .is_some());
        // Unknown id: None, nothing changes.
        assert_eq!(
            reg.update(
                "gw-deadbeef",
                GatewayInput {
                    url: String::new(),
                    label: None,
                    wireguard: None,
                },
            ),
            Ok(None)
        );
    }

    #[test]
    fn gateway_registry_remove_fires_hook_and_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.path().join("config.json"),
        }));
        let hook_cell: Arc<OnceLock<GatewayRemoveHook>> = Arc::new(OnceLock::new());
        let removed_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&removed_ids);
        hook_cell
            .set(Arc::new(move |id: &str| {
                sink.lock().unwrap().push(id.to_string());
            }))
            .ok()
            .expect("hook installs once");
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&hook_cell),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        assert_eq!(reg.remove("gw-deadbeef"), Ok(false));
        assert!(removed_ids.lock().unwrap().is_empty());
        let added = reg
            .add(GatewayInput {
                url: "https://gw.chan.app".to_string(),
                label: None,
                wireguard: None,
            })
            .expect("add");
        assert_eq!(reg.remove(&added.id), Ok(true));
        assert_eq!(*removed_ids.lock().unwrap(), vec![added.id]);
        assert!(reg.list().is_empty());
    }

    #[test]
    fn gateway_wireguard_path_round_trips_and_an_old_row_reads() {
        // A row written before the field reads with none, and writes none
        // back, so a downgrade reads the same file.
        let old: Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-1a2b3c4d",
            "url": "https://gw.chan.app"
        }))
        .unwrap();
        assert_eq!(old.wireguard, None);
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("wireguard"), "{text}");
        let with: Gateway = serde_json::from_value(serde_json::json!({
            "id": "gw-1a2b3c4d",
            "url": "https://gw.chan.app",
            "wireguard": "/home/u/wg/chan.conf"
        }))
        .unwrap();
        assert_eq!(
            with.wireguard.as_deref(),
            Some(std::path::Path::new("/home/u/wg/chan.conf"))
        );
        let text = serde_json::to_string(&with).unwrap();
        assert!(
            text.contains("\"wireguard\":\"/home/u/wg/chan.conf\""),
            "{text}"
        );
        let back: Gateway = serde_json::from_str(&text).unwrap();
        assert_eq!(back, with);
    }

    /// A 32-byte key as `wg genkey` prints one; it stands in for the
    /// private key every refusal below must not echo.
    const WG_PRIVATE_KEY: &str = "yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=";
    const WG_PEER_KEY: &str = "xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=";

    fn wg_text() -> String {
        format!(
            "[Interface]\nPrivateKey = {WG_PRIVATE_KEY}\nAddress = 10.7.0.2/32\n\
             [Peer]\nPublicKey = {WG_PEER_KEY}\nEndpoint = 192.0.2.1:51820\n\
             AllowedIPs = 10.7.0.1/32\n"
        )
    }

    /// An owner-only wg-quick file named `name` under `dir`.
    fn wg_file(dir: &std::path::Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    /// A registry over a config holding `gateways`, with a fabric started
    /// over them on the test's runtime, as `main` starts it before the
    /// embedded server serves the launcher.
    async fn gateway_registry_over(
        dir: &std::path::Path,
        gateways: Vec<Gateway>,
    ) -> (
        Arc<Mutex<ConfigStore>>,
        Arc<crate::wireguard::WireguardFabric>,
        GatewayConfigRegistry,
    ) {
        let store = Arc::new(Mutex::new(ConfigStore {
            path: dir.join("config.json"),
        }));
        if !gateways.is_empty() {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways = gateways.clone();
            guard.save(&cfg).unwrap();
        }
        let fabric = Arc::new(crate::wireguard::start(&gateways).await);
        let manager = Arc::new(crate::gateway::GatewayManager::default());
        manager.set_wireguard(Arc::clone(&fabric)).unwrap();
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::clone(&manager),
        );
        (store, fabric, reg)
    }

    fn wg_input(url: &str, wireguard: Option<&str>) -> GatewayInput {
        GatewayInput {
            url: url.to_string(),
            label: None,
            wireguard: wireguard.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn gateway_registry_add_and_update_read_the_wireguard_file_and_refuse_a_bad_one() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fabric, reg) = gateway_registry_over(dir.path(), Vec::new()).await;
        let good = wg_file(dir.path(), "good.conf", &wg_text());
        let bad_line = wg_file(
            dir.path(),
            "bad.conf",
            &wg_text().replace("10.7.0.2/32", "nowhere"),
        );
        let url = "https://gw.chan.app";

        // A bad file is refused with the reader's message, the path, the
        // line and the key and never the private key, and nothing is stored.
        let err = reg
            .add(wg_input(url, Some(bad_line.to_str().unwrap())))
            .expect_err("a bad line is refused");
        assert!(err.contains(&bad_line.display().to_string()), "{err}");
        assert!(err.contains("line 3"), "{err}");
        assert!(err.contains("Address"), "{err}");
        assert!(!err.contains(WG_PRIVATE_KEY), "{err}");
        assert!(reg.list().is_empty());
        // So are a relative path and a missing file.
        let err = reg
            .add(wg_input(url, Some("wg/chan.conf")))
            .expect_err("a relative path is refused");
        assert!(err.contains("absolute"), "{err}");
        let missing = dir.path().join("absent.conf");
        let err = reg
            .add(wg_input(url, Some(missing.to_str().unwrap())))
            .expect_err("a missing file is refused");
        assert!(err.contains(&missing.display().to_string()), "{err}");
        assert!(reg.list().is_empty());

        // A good file is stored as given, trimmed, and its tunnel starts in
        // the running process.
        let added = reg
            .add(wg_input(url, Some(&format!("  {}  ", good.display()))))
            .expect("add");
        assert_eq!(added.wireguard.as_deref(), good.to_str());
        assert_eq!(added.wireguard_status.as_deref(), Some("connecting"));
        assert_eq!(added.last_error, None);
        assert_eq!(fabric.tunnels(), 1);
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].wireguard.as_deref(), Some(good.as_path()));

        // Update refuses a bad file and keeps the stored one.
        let err = reg
            .update(&added.id, wg_input(url, Some(bad_line.to_str().unwrap())))
            .expect_err("a bad line is refused on update");
        assert!(err.contains("line 3"), "{err}");
        assert!(!err.contains(WG_PRIVATE_KEY), "{err}");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].wireguard.as_deref(), Some(good.as_path()));
        // A blank, like an absent one, clears it, and the file loses the key.
        let cleared = reg
            .update(&added.id, wg_input("", Some("  ")))
            .expect("update")
            .expect("row exists");
        assert_eq!(cleared.wireguard, None);
        assert_eq!(cleared.wireguard_status, None);
        assert_eq!(fabric.tunnels(), 0, "a cleared file retires its tunnel");
        let cfg = store.lock().unwrap().get().unwrap();
        assert_eq!(cfg.gateways[0].wireguard, None);
        let text = fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!text.contains("wireguard"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gateway_registry_refuses_a_shared_wireguard_file_naming_the_fix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (_store, _fabric, reg) = gateway_registry_over(dir.path(), Vec::new()).await;
        let shared = wg_file(dir.path(), "shared.conf", &wg_text());
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
        let err = reg
            .add(wg_input(
                "https://gw.chan.app",
                Some(shared.to_str().unwrap()),
            ))
            .expect_err("a shared file is refused");
        assert!(err.contains("mode 644"), "{err}");
        assert!(
            err.contains(&format!("chmod 600 {}", shared.display())),
            "{err}"
        );
        assert!(!err.contains(WG_PRIVATE_KEY), "{err}");
        assert!(reg.list().is_empty());
    }

    #[tokio::test]
    async fn gateway_list_projects_the_live_fabric() {
        let lines = crate::devserver::log_capture::Lines::default();
        let _capture = lines.install();
        let started = || {
            lines
                .infos()
                .iter()
                .filter(|line| line.contains("gateway WireGuard tunnel started"))
                .count()
        };
        let dir = tempfile::tempdir().unwrap();
        let a_file = wg_file(dir.path(), "a.conf", &wg_text());
        let b_file = wg_file(
            dir.path(),
            "b.conf",
            &wg_text().replace("10.7.0.2/32", "nowhere"),
        );
        let other = wg_file(dir.path(), "other.conf", &wg_text());
        let row = |id: &str, url: &str, wireguard: Option<&PathBuf>| Gateway {
            id: id.to_string(),
            url: url.to_string(),
            label: String::new(),
            enabled: true,
            added_at: 0,
            native_trust: Vec::new(),
            wireguard: wireguard.cloned(),
            wireguard_public_key: None,
            wireguard_enrolled_key: None,
            wireguard_enrollment: None,
            wireguard_cleanup: None,
            wireguard_hosts: Vec::new(),
        };
        // The start runs A's tunnel and refuses B's file.
        let (_store, fabric, reg) = gateway_registry_over(
            dir.path(),
            vec![
                row("gw-aaaaaaaa", "https://a.example", Some(&a_file)),
                row("gw-bbbbbbbb", "https://b.example", Some(&b_file)),
                row("gw-cccccccc", "https://c.example", None),
            ],
        )
        .await;
        assert_eq!(started(), 1);
        let by_id = |id: &str| reg.list().into_iter().find(|e| e.id == id).unwrap();
        let a_row = by_id("gw-aaaaaaaa");
        assert_eq!(a_row.wireguard.as_deref(), a_file.to_str());
        assert_eq!(a_row.wireguard_status.as_deref(), Some("connecting"));
        assert_eq!(a_row.last_error, None);
        let b_row = by_id("gw-bbbbbbbb");
        assert_eq!(b_row.wireguard_status, None);
        let reason = b_row.last_error.expect("B's refusal is its last_error");
        assert!(reason.starts_with("WireGuard: "), "{reason}");
        assert!(reason.contains(&b_file.display().to_string()), "{reason}");
        assert!(reason.contains("line 3"), "{reason}");
        assert!(!reason.contains(WG_PRIVATE_KEY), "{reason}");
        let plain_row = by_id("gw-cccccccc");
        assert_eq!(plain_row.wireguard, None);
        assert_eq!(plain_row.wireguard_status, None);
        assert_eq!(plain_row.last_error, None);

        // A changes its file: the new file runs at once.
        let changed = reg
            .update("gw-aaaaaaaa", wg_input("", Some(other.to_str().unwrap())))
            .unwrap()
            .unwrap();
        assert_eq!(changed.wireguard.as_deref(), other.to_str());
        assert_eq!(changed.wireguard_status.as_deref(), Some("connecting"));
        assert_eq!(started(), 2);
        assert_eq!(fabric.status("gw-aaaaaaaa", Some(&a_file)), None);
        // A save that leaves the path alone restarts nothing.
        reg.update("gw-aaaaaaaa", wg_input("", Some(other.to_str().unwrap())))
            .unwrap()
            .unwrap();
        assert_eq!(started(), 2);
        // B drops its file: the refusal no longer applies.
        let dropped = reg
            .update("gw-bbbbbbbb", wg_input("", None))
            .unwrap()
            .unwrap();
        assert_eq!(dropped.last_error, None);
        assert_eq!(dropped.wireguard_status, None);
        // A plain row that gains a file runs it at once.
        let gained = reg
            .update("gw-cccccccc", wg_input("", Some(a_file.to_str().unwrap())))
            .unwrap()
            .unwrap();
        assert_eq!(gained.wireguard_status.as_deref(), Some("connecting"));
        assert_eq!(started(), 3);
        assert_eq!(fabric.tunnels(), 2);
        // Removing a row retires its tunnel.
        assert!(reg.remove("gw-cccccccc").unwrap());
        assert_eq!(fabric.tunnels(), 1);
        assert_eq!(fabric.status("gw-cccccccc", Some(&a_file)), None);
    }

    #[tokio::test]
    async fn gateway_list_projects_each_enrolled_ingress_in_discovery_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, _peers) =
            crate::wireguard::tests::enrolled_peers(dir.path(), "gw-multi").await;
        let (store, fabric, reg) = gateway_registry_over(dir.path(), vec![gateway.clone()]).await;
        let live = chan_wireguard::Status {
            handshake: chan_wireguard::HandshakeState::Live(std::time::Duration::ZERO),
            endpoint: Some("127.0.0.1:9".parse().unwrap()),
            tx_bytes: 0,
            rx_bytes: 0,
            resolution_error: None,
            resolution_stalled: false,
        };
        fabric.set_test_status(&gateway.id, live.clone());
        let projected = || serde_json::to_value(reg.list().remove(0)).unwrap();
        assert_eq!(
            projected()["wireguard_ingresses"],
            serde_json::json!([
                {"id": "p1", "status": "up"},
                {"id": "p2", "status": "connecting"},
            ])
        );
        assert_eq!(projected()["wireguard_status"], "connecting");
        fabric.set_test_status(
            &gateway.id,
            chan_wireguard::Status {
                handshake: chan_wireguard::HandshakeState::Lost(std::time::Duration::from_secs(
                    200,
                )),
                resolution_error: Some("endpoint lookup timed out".into()),
                resolution_stalled: true,
                ..live
            },
        );
        let lost = "lost; no handshake for 3 min; endpoint lookup timed out; stalled, waiting for the system resolver";
        assert_eq!(projected()["wireguard_ingresses"][0]["status"], lost);
        assert_eq!(projected()["wireguard_status"], lost);

        gateway
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .reverse();
        {
            let mut store = store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways = vec![gateway.clone()];
            store.save(&cfg).unwrap();
            fabric.adopt_gateway(&gateway).unwrap().unwrap();
        }
        assert_eq!(
            projected()["wireguard_ingresses"],
            serde_json::json!([
                {"id": "p2", "status": "connecting"},
                {"id": "p1", "status": lost},
            ])
        );
        assert_eq!(projected()["wireguard_status"], lost);
    }

    #[tokio::test]
    async fn gateway_list_keeps_one_fabric_view_across_reconcile() {
        for refused_before in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut gateway, _peers) =
                crate::wireguard::tests::enrolled_peers(dir.path(), "gw-multi").await;
            let (_store, fabric, reg) =
                gateway_registry_over(dir.path(), vec![gateway.clone()]).await;
            if refused_before {
                fabric.retire(&gateway.id);
                fabric.refuse_start("gw-multi/p1");
                fabric.refuse_start("gw-multi/p2");
                fabric.adopt_gateway(&gateway).unwrap().unwrap_err();
            }
            let before = reg.list().remove(0);
            for (index, ingress) in gateway
                .wireguard_enrollment
                .as_mut()
                .unwrap()
                .ingresses
                .iter_mut()
                .enumerate()
            {
                ingress.id = format!("p{}", index + 3);
                if !refused_before {
                    fabric.refuse_start(&format!("{}/{}", gateway.id, ingress.id));
                }
            }
            let reconciled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let writer = Arc::new(Mutex::new(None));
            let writer_slot = Arc::clone(&writer);
            let lock_observed = Arc::clone(&locked);
            let ran = Arc::clone(&reconciled);
            let changing = Arc::clone(&fabric);
            fabric.on_next_summary_read(move || {
                let held = changing.view_lock_is_held();
                lock_observed.store(held, std::sync::atomic::Ordering::SeqCst);
                let reconcile = move || {
                    let result = changing.adopt_gateway(&gateway).unwrap();
                    assert_eq!(result.is_ok(), refused_before);
                    ran.store(true, std::sync::atomic::Ordering::SeqCst);
                };
                if held {
                    let (started, ready) = std::sync::mpsc::channel();
                    *writer_slot.lock().unwrap() = Some(std::thread::spawn(move || {
                        started.send(()).unwrap();
                        reconcile();
                    }));
                    ready
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                } else {
                    reconcile();
                }
            });
            let answer = reg.list().remove(0);
            if let Some(writer) = writer.lock().unwrap().take() {
                writer.join().unwrap();
            }
            assert!(
                reconciled.load(std::sync::atomic::Ordering::SeqCst),
                "the competing reconcile completed"
            );
            assert_eq!(
                answer.wireguard_ingresses, before.wireguard_ingresses,
                "one list answer must keep its ingress snapshot across reconcile"
            );
            assert_eq!(
                answer.wireguard_status, before.wireguard_status,
                "one list answer must keep its summary snapshot across reconcile"
            );
            assert_eq!(
                answer.last_error, before.last_error,
                "one list answer must keep its refusal snapshot across reconcile"
            );
            assert!(
                locked.load(std::sync::atomic::Ordering::SeqCst),
                "the fabric registry must stay locked between summary and ingress reads"
            );
            let after = reg.list().remove(0);
            assert_eq!(
                after
                    .wireguard_ingresses
                    .iter()
                    .map(|ingress| ingress.id.as_str())
                    .collect::<Vec<_>>(),
                ["p3", "p4"]
            );
            assert_ne!(after.wireguard_status, before.wireguard_status);
            assert_ne!(after.last_error, before.last_error);
        }
    }

    #[tokio::test]
    async fn gateway_list_keeps_refused_ingresses_visible() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, _peers) =
            crate::wireguard::tests::enrolled_peers(dir.path(), "gw-multi").await;
        let (_store, fabric, reg) = gateway_registry_over(dir.path(), vec![gateway.clone()]).await;
        fabric.retire(&gateway.id);
        fabric.refuse_start("gw-multi/p2");
        fabric.adopt_gateway(&gateway).unwrap().unwrap();
        let projected = serde_json::to_value(reg.list().remove(0)).unwrap();
        assert_eq!(
            projected["wireguard_ingresses"],
            serde_json::json!([
                {"id": "p1", "status": "connecting"},
                {"id": "p2", "status": "WireGuard: injected socket refusal"},
            ])
        );
        assert_eq!(projected["wireguard_status"], "connecting");
        assert_eq!(
            projected["last_error"],
            "gw-multi/p2: WireGuard: injected socket refusal"
        );
        fabric.retire(&gateway.id);
        fabric.refuse_start("gw-multi/p1");
        fabric.adopt_gateway(&gateway).unwrap().unwrap_err();
        let projected = serde_json::to_value(reg.list().remove(0)).unwrap();
        assert_eq!(
            projected["wireguard_ingresses"],
            serde_json::json!([
                {"id": "p1", "status": "WireGuard: injected socket refusal"},
                {"id": "p2", "status": "WireGuard: injected socket refusal"},
            ])
        );
        assert!(projected["wireguard_status"].is_null());
    }

    #[tokio::test]
    async fn gateway_list_keeps_sole_legacy_ingress_on_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, _peers) =
            crate::wireguard::tests::enrolled_peers(dir.path(), "gw-legacy").await;
        let ingresses = &mut gateway.wireguard_enrollment.as_mut().unwrap().ingresses;
        ingresses.truncate(1);
        ingresses[0].id = crate::wireguard_keys::LEGACY_INGRESS_ID.into();
        let (_store, fabric, reg) = gateway_registry_over(dir.path(), vec![gateway.clone()]).await;
        let projected = || serde_json::to_value(reg.list().remove(0)).unwrap();
        assert_eq!(projected()["wireguard_ingresses"], serde_json::json!([]));
        assert_eq!(projected()["wireguard_status"], "connecting");
        assert!(projected()["last_error"].is_null());
        assert_eq!(fabric.tunnels(), 1);

        fabric.retire(&gateway.id);
        fabric.refuse_start("gw-legacy/legacy");
        fabric.adopt_gateway(&gateway).unwrap().unwrap_err();
        assert_eq!(projected()["wireguard_ingresses"], serde_json::json!([]));
        assert!(projected()["wireguard_status"].is_null());
        assert_eq!(
            projected()["last_error"],
            "WireGuard: injected socket refusal"
        );
    }

    #[tokio::test]
    async fn gateway_list_keeps_legacy_beside_another_ingress() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, _peers) =
            crate::wireguard::tests::enrolled_peers(dir.path(), "gw-multi").await;
        gateway.wireguard_enrollment.as_mut().unwrap().ingresses[0].id =
            crate::wireguard_keys::LEGACY_INGRESS_ID.into();
        let (_store, fabric, reg) = gateway_registry_over(dir.path(), vec![gateway]).await;
        let projected = serde_json::to_value(reg.list().remove(0)).unwrap();
        assert_eq!(
            projected["wireguard_ingresses"],
            serde_json::json!([
                {"id": "legacy", "status": "connecting"},
                {"id": "p2", "status": "connecting"},
            ])
        );
        assert_eq!(projected["wireguard_status"], "connecting");
        assert!(projected["last_error"].is_null());
        assert_eq!(fabric.tunnels(), 2);
    }

    #[tokio::test]
    async fn gateway_list_projects_one_ingress_and_omits_manual_and_retired_rows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut gateway, _peers) =
            crate::wireguard::tests::enrolled_peers(dir.path(), "gw-multi").await;
        gateway
            .wireguard_enrollment
            .as_mut()
            .unwrap()
            .ingresses
            .truncate(1);
        let (store, fabric, reg) = gateway_registry_over(dir.path(), vec![gateway.clone()]).await;
        let projected = || serde_json::to_value(reg.list().remove(0)).unwrap();
        assert_eq!(
            projected()["wireguard_ingresses"],
            serde_json::json!([{"id": "p1", "status": "connecting"}])
        );
        assert_eq!(projected()["wireguard_status"], "connecting");
        {
            let mut store = store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways[0]
                .wireguard_enrollment
                .as_mut()
                .unwrap()
                .key_file = dir.path().join("not-adopted.key");
            store.save(&cfg).unwrap();
        }
        assert_eq!(projected()["wireguard_ingresses"], serde_json::json!([]));
        {
            let mut store = store.lock().unwrap();
            let mut cfg = store.get().unwrap();
            cfg.gateways = vec![gateway.clone()];
            store.save(&cfg).unwrap();
        }
        fabric.retire(&gateway.id);
        assert_eq!(projected()["wireguard_ingresses"], serde_json::json!([]));
        assert!(projected()["wireguard_status"].is_null());

        let file = wg_file(dir.path(), "manual.conf", &wg_text());
        let manual = reg
            .add(wg_input(
                "https://manual.example",
                Some(file.to_str().unwrap()),
            ))
            .unwrap();
        let manual = serde_json::to_value(manual).unwrap();
        assert_eq!(manual["wireguard_ingresses"], serde_json::json!([]));
        assert_eq!(manual["wireguard_status"], "connecting");
    }

    /// A gateway's discovery document on a loopback listener, carrying
    /// `wireguard` when given: its origin and its server.
    async fn discovery_stub(
        wireguard: Option<serde_json::Value>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let o = origin.clone();
        let app = axum::Router::new().route(
            "/.well-known/chan-gateway",
            axum::routing::get(move || {
                let o = o.clone();
                let wireguard = wireguard.clone();
                async move {
                    let mut doc = serde_json::json!({
                        "kind": "chan-gateway",
                        "api_version": 1,
                        "identity_origin": o,
                        "desktop_authorize_url": format!("{o}/desktop/authorize"),
                        "desktop_entry_url": format!("{o}/desktop/v1/devserver/entry"),
                        "devserver_proxy_origin": "https://proxy.chan.app",
                        "devserver_proxy_host_depth": 2,
                    });
                    if let Some(entry) = wireguard {
                        doc["wireguard"] = entry;
                    }
                    axum::Json(doc)
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, server)
    }

    /// A config store under `home` as the desktop lays it out
    /// (`desktop/config.json`) holding one gateway row `id` at `url`.
    fn store_with_gateway(home: &Path, id: &str, url: &str) -> Arc<Mutex<ConfigStore>> {
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            home.join("desktop").join("config.json"),
        )));
        let mut guard = store.lock().unwrap();
        let mut cfg = guard.get().unwrap();
        cfg.gateways.push(Gateway {
            id: id.to_string(),
            url: url.to_string(),
            label: String::new(),
            enabled: true,
            added_at: 0,
            native_trust: Vec::new(),
            wireguard: None,
            wireguard_public_key: None,
            wireguard_enrolled_key: None,
            wireguard_enrollment: None,
            wireguard_cleanup: None,
            wireguard_hosts: Vec::new(),
        });
        guard.save(&cfg).unwrap();
        drop(guard);
        store
    }

    fn stored_gateway(store: &Arc<Mutex<ConfigStore>>, id: &str) -> Gateway {
        store
            .lock()
            .unwrap()
            .get()
            .unwrap()
            .gateway(id)
            .unwrap()
            .clone()
    }

    /// The public key the private key in `path` derives, base64.
    fn public_of_key_file(path: &Path) -> String {
        use base64::Engine;
        let text = fs::read_to_string(path).unwrap();
        let bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
            .decode(text.trim_end())
            .unwrap()
            .try_into()
            .unwrap();
        let secret = chan_wireguard::x25519::StaticSecret::from(bytes);
        base64::engine::general_purpose::STANDARD
            .encode(chan_wireguard::x25519::PublicKey::from(&secret).as_bytes())
    }

    fn wireguard_entry() -> serde_json::Value {
        serde_json::json!({"endpoint": "wg.chan.app:51820", "public_key": WG_PEER_KEY})
    }

    #[tokio::test]
    async fn generate_wireguard_key_writes_the_key_and_stores_its_public_half() {
        let (origin, server) = discovery_stub(Some(wireguard_entry())).await;
        let home = tempfile::tempdir().unwrap();
        let id = "gw-1a2b3c4d";
        let store = store_with_gateway(home.path(), id, &origin);
        let manager = crate::gateway::GatewayManager::default();
        let WireguardKeyOutcome::Generated(entry) =
            generate_wireguard_key(&store, &manager, id).await.unwrap()
        else {
            panic!("a gateway that enrolls peers gets a key");
        };
        let dir = home.path().join("desktop").join("wireguard");
        let key_file = crate::wireguard_keys::key_path(&dir, id);
        let public = public_of_key_file(&key_file);
        assert_eq!(entry.wireguard_public_key.as_deref(), Some(public.as_str()));
        assert!(!entry.wireguard_enrolled);
        assert_eq!(
            stored_gateway(&store, id).wireguard_public_key.as_deref(),
            Some(public.as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&key_file), 0o600);
        }
        // The private key is in its file and nowhere in the config.
        let private = fs::read_to_string(&key_file).unwrap();
        let private = private.trim_end();
        let config = fs::read_to_string(home.path().join("desktop").join("config.json")).unwrap();
        assert!(config.contains(&public), "the control finds the public key");
        assert!(!config.contains(private));

        // Once enrolled, the key reads as enrolled; a new key replaces the
        // file and the row and reads as not enrolled.
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways[0].wireguard_enrolled_key = Some(public.clone());
            guard.save(&cfg).unwrap();
        }
        let gw = stored_gateway(&store, id);
        assert!(entry_from_gateway(&gw, None, None).wireguard_enrolled);
        let WireguardKeyOutcome::Generated(again) =
            generate_wireguard_key(&store, &manager, id).await.unwrap()
        else {
            panic!("generating again answers the row");
        };
        let replaced = public_of_key_file(&key_file);
        assert_ne!(replaced, public);
        assert_eq!(
            again.wireguard_public_key.as_deref(),
            Some(replaced.as_str())
        );
        assert!(!again.wireguard_enrolled);
        let gw = stored_gateway(&store, id);
        assert_eq!(gw.wireguard_public_key.as_deref(), Some(replaced.as_str()));
        assert_eq!(gw.wireguard_enrolled_key.as_deref(), Some(public.as_str()));

        // Removing the row deletes its key and client file.
        let conf = crate::wireguard_keys::conf_path(&dir, id);
        fs::write(&conf, "client file").unwrap();
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        assert!(reg.remove(id).unwrap());
        assert!(!key_file.exists());
        assert!(!conf.exists());
        server.abort();
    }

    #[tokio::test]
    async fn generate_wireguard_key_refuses_a_gateway_that_enrolls_no_peers() {
        let (origin, server) = discovery_stub(None).await;
        let home = tempfile::tempdir().unwrap();
        let store = store_with_gateway(home.path(), "gw-1a2b3c4d", &origin);
        let manager = crate::gateway::GatewayManager::default();
        let outcome = generate_wireguard_key(&store, &manager, "gw-1a2b3c4d").await;
        assert!(
            matches!(outcome, Ok(WireguardKeyOutcome::NotOffered)),
            "{outcome:?}"
        );
        assert!(!home.path().join("desktop").join("wireguard").exists());
        assert_eq!(
            stored_gateway(&store, "gw-1a2b3c4d").wireguard_public_key,
            None
        );
        // An unknown id is not found, before any discovery.
        let outcome = generate_wireguard_key(&store, &manager, "gw-ghost0000").await;
        assert!(
            matches!(outcome, Ok(WireguardKeyOutcome::NotFound)),
            "{outcome:?}"
        );
        server.abort();

        // A discovery that fails writes nothing either and says why.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server =
            tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        let store = store_with_gateway(home.path(), "gw-1a2b3c4d", &origin);
        let err = generate_wireguard_key(&store, &manager, "gw-1a2b3c4d")
            .await
            .expect_err("a failed discovery is an error");
        assert!(err.starts_with("gateway discovery failed: "), "{err}");
        assert!(err.contains("404"), "{err}");
        assert!(!home.path().join("desktop").join("wireguard").exists());
        server.abort();
    }

    fn cleanup_enrollment(store: &Arc<Mutex<ConfigStore>>) -> crate::wireguard_keys::Enrollment {
        let dir = store.lock().unwrap().wireguard_dir();
        let key = fs::read_to_string(dir.join("gw-cleanup.key")).unwrap();
        let config = chan_wireguard::config::Config::parse(
            &wg_text()
                .replace(WG_PRIVATE_KEY, key.trim())
                .replace("192.0.2.1", "192.0.2.2"),
        )
        .unwrap();
        crate::wireguard_keys::Enrollment {
            public_key: public_of_key_file(&dir.join("gw-cleanup.key")),
            ingresses: vec![WireguardIngress {
                id: "p1".into(),
                endpoint: config.peer.endpoint.to_string(),
                public_key: WG_PEER_KEY.into(),
                hosts: Vec::new(),
            }],
            config,
        }
    }

    fn cleanup_store(home: &Path) -> (Arc<Mutex<ConfigStore>>, PathBuf) {
        let store = store_with_gateway(home, "gw-cleanup", "https://gw.invalid");
        let dir = store.lock().unwrap().wireguard_dir();
        fs::create_dir_all(&dir).unwrap();
        wg_file(&dir, "gw-cleanup.key", &format!("{WG_PRIVATE_KEY}\n"));
        let old = wg_file(&dir, "gw-cleanup.conf", &wg_text());
        let mut guard = store.lock().unwrap();
        let mut cfg = guard.get().unwrap();
        cfg.gateways[0].wireguard = Some(old.clone());
        cfg.gateways[0].wireguard_public_key =
            Some(public_of_key_file(&dir.join("gw-cleanup.key")));
        cfg.gateways[0].wireguard_enrolled_key = cfg.gateways[0].wireguard_public_key.clone();
        guard.save(&cfg).unwrap();
        drop(guard);
        (store, old)
    }

    #[cfg(unix)]
    #[test]
    fn enrollment_cleanup_retries_after_key_change_and_restart() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let (store, old) = cleanup_store(home.path());
        let manager = crate::gateway::GatewayManager::default();
        let (recorded, _) =
            record_wireguard_enrollment(&store, &manager, "gw-cleanup", cleanup_enrollment(&store))
                .unwrap();
        let dir = old.parent().unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
        let result = finish_wireguard_enrollment(&store, "gw-cleanup", &recorded);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.unwrap_err().contains("removing"));
        assert!(old.exists(), "failed removal keeps the old file");
        let pending = stored_gateway(&store, "gw-cleanup")
            .wireguard_cleanup
            .unwrap();
        assert_eq!(
            pending,
            WireguardCleanup::new(old.clone(), &fs::read(&old).unwrap())
        );
        let persisted = fs::read_to_string(home.path().join("desktop/config.json")).unwrap();
        assert!(
            !persisted.contains(WG_PRIVATE_KEY),
            "the cleanup stores no private material"
        );
        let public = crate::wireguard_keys::generate(dir, "gw-cleanup").unwrap();
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways[0].wireguard_public_key = Some(public);
            guard.save(&cfg).unwrap();
        }
        let (next, _) =
            record_wireguard_enrollment(&store, &manager, "gw-cleanup", cleanup_enrollment(&store))
                .unwrap();
        // A crash after this enrollment's save cannot lose an older kept cleanup.
        drop(next);
        drop(store);
        let restarted = Arc::new(Mutex::new(ConfigStore::at_path(
            home.path().join("desktop/config.json"),
        )));
        assert_eq!(migrate_wireguard_enrollments(&restarted).unwrap(), 0);
        assert!(
            !old.exists(),
            "startup must retry the kept removal across key changes"
        );
    }

    #[test]
    fn enrollment_cleanup_replacement_is_kept_and_reported_once() {
        for case in ["changed", "gone", "active", "other-path"] {
            let lines = crate::devserver::log_capture::Lines::default();
            let _capture = lines.install();
            let home = tempfile::tempdir().unwrap();
            let (store, old) = cleanup_store(home.path());
            let manager = crate::gateway::GatewayManager::default();
            let (recorded, _) = record_wireguard_enrollment(
                &store,
                &manager,
                "gw-cleanup",
                cleanup_enrollment(&store),
            )
            .unwrap();
            let other = old.with_file_name("operator.conf");
            fs::copy(&old, &other).unwrap();
            {
                let mut guard = store.lock().unwrap();
                let mut cfg = guard.get().unwrap();
                cfg.gateways[0].wireguard_cleanup = recorded.legacy_file.clone();
                match case {
                    "changed" => {
                        fs::write(&old, wg_text().replace("192.0.2.1", "192.0.2.3")).unwrap();
                    }
                    "gone" => fs::remove_file(&old).unwrap(),
                    "active" => cfg.gateways[0].wireguard = Some(old.clone()),
                    "other-path" => {
                        cfg.gateways[0].wireguard_cleanup.as_mut().unwrap().path = other.clone()
                    }
                    _ => unreachable!(),
                }
                guard.save(&cfg).unwrap();
            }
            let before = fs::read(&old).ok();
            retry_wireguard_cleanup(&store, "gw-cleanup").unwrap();
            assert_eq!(
                fs::read(&old).ok(),
                before,
                "{case}: a replacement stays untouched"
            );
            assert!(
                other.exists(),
                "a saved cleanup path cannot name another file"
            );
            assert!(stored_gateway(&store, "gw-cleanup")
                .wireguard_cleanup
                .is_none());
            let config = home.path().join("desktop/config.json");
            let bytes = fs::read(&config).unwrap();
            let modified = fs::metadata(&config).unwrap().modified().unwrap();
            migrate_wireguard_enrollments(&store).unwrap();
            retry_wireguard_cleanup(&store, "gw-cleanup").unwrap();
            assert_eq!(
                fs::read(&old).ok(),
                before,
                "a later startup must not rediscover a discarded cleanup"
            );
            assert_eq!(fs::read(&config).unwrap(), bytes);
            assert_eq!(fs::metadata(&config).unwrap().modified().unwrap(), modified);
            let log = [lines.infos(), lines.warnings()].concat();
            assert_eq!(
                log.iter()
                    .filter(|line| line.contains("cleanup cleared"))
                    .count(),
                1,
                "completion is logged once: {log:?}"
            );
            assert!(!log.join(" ").contains(WG_PRIVATE_KEY));
        }
    }

    #[test]
    fn enrollment_cleanup_requires_a_kept_current_commit() {
        let home = tempfile::tempdir().unwrap();
        let (store, old) = cleanup_store(home.path());
        let manager = crate::gateway::GatewayManager::default();
        let (recorded, _) =
            record_wireguard_enrollment(&store, &manager, "gw-cleanup", cleanup_enrollment(&store))
                .unwrap();
        assert!(old.exists());
        assert!(
            stored_gateway(&store, "gw-cleanup")
                .wireguard_cleanup
                .is_none(),
            "unkept credentials cannot schedule removal"
        );
        restore_wireguard_enrollment(&store, &manager, "gw-cleanup", &recorded).unwrap();
        finish_wireguard_enrollment(&store, "gw-cleanup", &recorded).unwrap();
        assert!(
            old.exists(),
            "a rolled-back commit cannot remove its prior file"
        );
        assert!(stored_gateway(&store, "gw-cleanup")
            .wireguard_cleanup
            .is_none());
        let mut next = cleanup_enrollment(&store);
        next.ingresses[0].endpoint = "192.0.2.9:51820".into();
        record_wireguard_enrollment(&store, &manager, "gw-cleanup", next).unwrap();
        finish_wireguard_enrollment(&store, "gw-cleanup", &recorded).unwrap();
        assert!(
            old.exists(),
            "a superseded commit cannot remove the pending commit's rollback file"
        );
        assert!(stored_gateway(&store, "gw-cleanup")
            .wireguard_cleanup
            .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn enrollment_cleanup_save_failures_preserve_the_retry() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let (store, old) = cleanup_store(home.path());
        let manager = crate::gateway::GatewayManager::default();
        let (recorded, _) =
            record_wireguard_enrollment(&store, &manager, "gw-cleanup", cleanup_enrollment(&store))
                .unwrap();
        let directory = home.path().join("desktop");
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
        let result = finish_wireguard_enrollment(&store, "gw-cleanup", &recorded);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err(), "cleanup must first persist its ownership");
        assert!(old.exists(), "a failed record save cannot remove the file");
        {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            cfg.gateways[0].wireguard_cleanup = recorded.legacy_file.clone();
            guard.save(&cfg).unwrap();
        }
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
        let result = {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let result = retry_wireguard_cleanup_locked(&mut guard, &mut cfg, "gw-cleanup");
            assert!(
                cfg.gateways[0].wireguard_cleanup.is_some(),
                "failed persistence must retain the in-memory retry too"
            );
            result
        };
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            result.is_err(),
            "clearing a completed removal must be persisted"
        );
        assert!(!old.exists());
        assert!(stored_gateway(&store, "gw-cleanup")
            .wireguard_cleanup
            .is_some());
        retry_wireguard_cleanup(&store, "gw-cleanup").unwrap();
        assert!(stored_gateway(&store, "gw-cleanup")
            .wireguard_cleanup
            .is_none());
    }

    #[test]
    fn gateway_row_writes_its_enrollment_fields_only_when_set() {
        // A row from before the fields reads with them empty.
        let old: Gateway = serde_json::from_str(
            r#"{"id":"gw-1a2b3c4d","url":"https://gw.chan.app","wireguard":"/w/a.conf"}"#,
        )
        .unwrap();
        assert_eq!(old.wireguard_public_key, None);
        assert_eq!(old.wireguard_enrolled_key, None);
        assert!(old.wireguard_hosts.is_empty());
        assert!(old.wireguard_cleanup.is_none());
        // A row without a key writes none of them.
        let json = serde_json::to_value(&old).unwrap();
        for key in [
            "wireguard_public_key",
            "wireguard_enrolled_key",
            "wireguard_hosts",
            "wireguard_cleanup",
        ] {
            assert!(json.get(key).is_none(), "{key} in {json}");
        }
        // A row with them round-trips.
        let mut row = old;
        row.wireguard_public_key = Some(WG_PEER_KEY.to_string());
        row.wireguard_enrolled_key = Some(WG_PEER_KEY.to_string());
        row.wireguard_hosts = vec![
            WireguardHost {
                name: "proxy.chan.app".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            },
            WireguardHost {
                name: "*.proxy.chan.app".into(),
                addresses: vec!["10.7.0.1".parse().unwrap(), "fd00:7::1".parse().unwrap()],
            },
        ];
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(
            json["wireguard_hosts"],
            serde_json::json!([
                {"name": "proxy.chan.app", "addresses": ["10.7.0.1"]},
                {"name": "*.proxy.chan.app", "addresses": ["10.7.0.1", "fd00:7::1"]},
            ])
        );
        let back: Gateway = serde_json::from_value(json).unwrap();
        assert_eq!(back, row);
    }

    #[test]
    fn gateway_entry_reads_enrolled_only_for_the_current_key() {
        let mut gw: Gateway =
            serde_json::from_str(r#"{"id":"gw-1a2b3c4d","url":"https://gw.chan.app"}"#).unwrap();
        let entry = entry_from_gateway(&gw, None, None);
        assert_eq!(entry.wireguard_public_key, None);
        assert!(!entry.wireguard_enrolled);
        gw.wireguard_public_key = Some(WG_PEER_KEY.to_string());
        let entry = entry_from_gateway(&gw, None, None);
        assert_eq!(entry.wireguard_public_key.as_deref(), Some(WG_PEER_KEY));
        assert!(
            !entry.wireguard_enrolled,
            "a key never sent is not enrolled"
        );
        gw.wireguard_enrolled_key = Some(WG_PEER_KEY.to_string());
        assert!(entry_from_gateway(&gw, None, None).wireguard_enrolled);
        gw.wireguard_enrolled_key = Some(WG_PRIVATE_KEY.to_string());
        assert!(
            !entry_from_gateway(&gw, None, None).wireguard_enrolled,
            "another key enrolled is not this one"
        );
        // An enrolled key with no current key is not an enrollment.
        gw.wireguard_public_key = None;
        assert!(!entry_from_gateway(&gw, None, None).wireguard_enrolled);
    }

    #[test]
    fn clearing_the_file_drops_the_host_map_and_the_enrolled_key() {
        let home = tempfile::tempdir().unwrap();
        let a = wg_file(home.path(), "a.conf", &wg_text());
        let b = wg_file(home.path(), "b.conf", &wg_text());
        let id = "gw-1a2b3c4d";
        let store = store_with_gateway(home.path(), id, "https://gw.chan.app");
        let enrolled = |file: &Path| {
            let mut guard = store.lock().unwrap();
            let mut cfg = guard.get().unwrap();
            let gw = &mut cfg.gateways[0];
            gw.wireguard = Some(file.to_path_buf());
            gw.wireguard_public_key = Some(WG_PEER_KEY.to_string());
            gw.wireguard_enrolled_key = Some(WG_PEER_KEY.to_string());
            gw.wireguard_hosts = vec![WireguardHost {
                name: "proxy.chan.app".into(),
                addresses: vec!["10.7.0.1".parse().unwrap()],
            }];
            guard.save(&cfg).unwrap();
        };
        let reg = GatewayConfigRegistry::new(
            Arc::clone(&store),
            Arc::new(OnceLock::new()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        // A save that keeps the file keeps the enrollment.
        enrolled(&a);
        let kept = reg
            .update(id, wg_input("", Some(a.to_str().unwrap())))
            .unwrap()
            .unwrap();
        assert!(kept.wireguard_enrolled);
        assert_eq!(stored_gateway(&store, id).wireguard_hosts.len(), 1);
        // Another file drops the map and keeps the enrolled key.
        let moved = reg
            .update(id, wg_input("", Some(b.to_str().unwrap())))
            .unwrap()
            .unwrap();
        assert!(moved.wireguard_enrolled);
        let gw = stored_gateway(&store, id);
        assert!(gw.wireguard_hosts.is_empty());
        assert_eq!(gw.wireguard_enrolled_key.as_deref(), Some(WG_PEER_KEY));
        // Clearing the file drops both and keeps the key.
        enrolled(&a);
        let cleared = reg.update(id, wg_input("", None)).unwrap().unwrap();
        assert!(!cleared.wireguard_enrolled);
        assert_eq!(cleared.wireguard_public_key.as_deref(), Some(WG_PEER_KEY));
        let gw = stored_gateway(&store, id);
        assert_eq!(gw.wireguard, None);
        assert!(gw.wireguard_hosts.is_empty());
        assert_eq!(gw.wireguard_enrolled_key, None);
        assert_eq!(gw.wireguard_public_key.as_deref(), Some(WG_PEER_KEY));
    }
}
