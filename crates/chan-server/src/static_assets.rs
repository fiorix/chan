//! Embedded SPA bundle and the fallback handler that serves it.
//!
//! `WebAssets` bakes `web/dist/` at compile time (release) or reads
//! from disk on each request (debug). The fallback handler returns
//! `index.html` for any path that isn't a baked asset and isn't an
//! `/api`/`/ws` route, so client-side routes work without server-side
//! awareness of them. The SPA shell gets boot metadata injected for its URL
//! prefix, settings, file and draft capabilities, and the desktop's WebKit
//! renderer and GPU answers.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

use crate::state::AppState;

/// Frontend bundle baked at compile time. The path is relative to
/// this crate's manifest. In debug builds rust-embed reads files
/// from disk on each request (so `npm run build` updates take
/// effect without a cargo rebuild). In release builds the bundle
/// is embedded; build.rs emits cargo:rerun-if-changed for every
/// file under web/dist so a re-bundled frontend triggers a relink.
#[derive(RustEmbed)]
#[folder = "../../web/dist/"]
struct WebAssets;

/// Launcher bundle baked at compile time, mirroring [`WebAssets`] but for
/// `web-launcher/dist/` -- the pure `/api/library/*` HTTP client served at the
/// devserver/library root `/` (the desktop launcher SPA and the gateway's
/// "Open devserver" both reach it through the transparent proxy). Same
/// debug-reads-from-disk / release-embeds behavior as `WebAssets`; build.rs
/// emits rerun-if-changed for the folder so a re-bundled launcher relinks.
#[derive(RustEmbed)]
#[folder = "../../web-launcher/dist/"]
struct LauncherAssets;

/// The launcher's 404 body when no bundle is on disk or embedded.
/// `web-launcher/` is build output with no `package.json`, so the hint names
/// the make recipe, which runs the npm install and the workspace-scoped build
/// from `web/`.
const LAUNCHER_NOT_BUILT: &str = "launcher bundle not built; run `make web-launcher`";

const SPA_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("no-store");
const ASSET_CACHE_CONTROL: HeaderValue =
    HeaderValue::from_static("public, max-age=31536000, immutable");
/// Bundle files served under a stable name (the `public/` icons, favicons,
/// `static/`): an upgrade can replace one at the same URL, so it is
/// revalidated instead of cached for a year.
const UNHASHED_CACHE_CONTROL: HeaderValue = HeaderValue::from_static("no-cache");
/// Where vite writes the content-hashed build output. Only names under it
/// change whenever their bytes do, which is what makes `immutable` safe.
const HASHED_ASSET_DIR: &str = "assets/";
const HOST_VARY: HeaderValue = HeaderValue::from_static("Host");

/// The launcher PWA manifest, served at `/manifest.webmanifest`. Static: the
/// launcher always mounts at the origin root, so `scope` and `start_url` are `/`
/// and every workspace / terminal prefix is a sibling that opens in-app. The
/// icons live in the launcher bundle's `public/` and ride the normal asset path.
/// The workspace-app shell gets NO manifest link (so a single workspace can't be
/// captured as its own app), and there is no service worker anywhere.
const LAUNCHER_MANIFEST: &str = r##"{
  "name": "Chan",
  "short_name": "Chan",
  "start_url": "/",
  "scope": "/",
  "display": "standalone",
  "background_color": "#1c1c1e",
  "theme_color": "#1c1c1e",
  "icons": [
    { "src": "/icon-192.png", "sizes": "192x192", "type": "image/png", "purpose": "any maskable" },
    { "src": "/icon-512.png", "sizes": "512x512", "type": "image/png", "purpose": "any maskable" }
  ]
}"##;

/// Single-page-app fallback: any path that doesn't match an /api or
/// /ws route, and doesn't correspond to a baked asset, returns
/// index.html so client-side routes work. For unknown /api paths
/// we return a real 404 instead of the SPA shell so callers don't
/// silently get HTML when they expected JSON.
pub async fn serve_static(State(state): State<Arc<AppState>>, uri: axum::http::Uri) -> Response {
    let path = uri.path();
    let webgl_renderer = webgl_renderer_hint(&uri);
    let gpu_available = gpu_hint(&uri);
    // Refuse to serve the SPA shell for /api or /ws misses; those
    // are programmatic surfaces, not browser navigation.
    if path.starts_with("/api") || path == "/ws" {
        return crate::error::err(StatusCode::NOT_FOUND, "not found".into());
    }
    let candidate = path.trim_start_matches('/');
    let is_index = candidate.is_empty() || candidate == "index.html";
    let candidate = if candidate.is_empty() {
        "index.html"
    } else {
        candidate
    };
    let settings_disabled = state.settings_disabled;
    // A workspace tenant's file surface rides its workspace; the shared
    // standalone terminal tenant carries this one, and only when the host
    // could construct it. Drafts likewise: constructed state IS the
    // capability.
    let files = state.standalone_files.is_some();
    let drafts = state
        .standalone_files
        .as_ref()
        .is_some_and(|f| f.drafts.is_some());
    if let Some(file) = WebAssets::get(candidate) {
        let body = if is_index {
            inject_chan_meta(
                &file.data,
                &state.prefix,
                settings_disabled,
                files,
                drafts,
                webgl_renderer,
                gpu_available,
            )
        } else {
            file.data.into_owned()
        };
        return with_static_cache_headers(
            ([(header::CONTENT_TYPE, content_type_for(candidate))], body).into_response(),
            is_index,
            candidate,
        );
    }
    // SPA fallback: route paths the frontend handles client-side.
    if let Some(file) = WebAssets::get("index.html") {
        let body = inject_chan_meta(
            &file.data,
            &state.prefix,
            settings_disabled,
            files,
            drafts,
            webgl_renderer,
            gpu_available,
        );
        return with_static_cache_headers(
            ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response(),
            true,
            "index.html",
        );
    }
    // No bundle baked / on disk yet (fresh clone, npm not run).
    (
        StatusCode::NOT_FOUND,
        "frontend bundle not built; run `cd web && npm install && npm run build`",
    )
        .into_response()
}

/// Read the renderer result appended by chan-desktop. The last recognized
/// value wins because the desktop appends its result to URLs that may already
/// carry a query string.
fn webgl_renderer_hint(uri: &axum::http::Uri) -> Option<bool> {
    uri.query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .filter_map(|(key, value)| {
                if key != "chan-renderer" {
                    return None;
                }
                match value.as_ref() {
                    "webgl" => Some(true),
                    "dom" => Some(false),
                    _ => None,
                }
            })
            .last()
    })
}

/// Read the desktop's GPU availability value, taking the last recognized one.
fn gpu_hint(uri: &axum::http::Uri) -> Option<bool> {
    uri.query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .filter_map(|(key, value)| {
                if key != "chan-gpu" {
                    return None;
                }
                match value.as_ref() {
                    "1" => Some(true),
                    "0" => Some(false),
                    _ => None,
                }
            })
            .last()
    })
}

/// Which launcher surface is being served. The single boot-time discriminator
/// the launcher SPA reads to split its capabilities: whether it may mutate the
/// registry, whether a desktop window bridge is attached, and whether it manages
/// its own windows in the browser. Emitted as `chan-launcher-surface` by
/// [`inject_launcher_meta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherSurface {
    /// Desktop loopback: registry-mutable AND a native window bridge.
    Desktop,
    /// Local devserver loopback: registry-mutable, no bridge; the browser
    /// manages its own windows (the PWA-leader surface).
    Devserver,
    /// No serve address, so nowhere to mount a workspace: read-only, no bridge.
    ReadOnly,
}

impl LauncherSurface {
    /// The `chan-launcher-surface` meta value. The value set is the wire
    /// contract the launcher's capability split reads.
    fn meta_value(self) -> &'static str {
        match self {
            LauncherSurface::Desktop => "desktop",
            LauncherSurface::Devserver => "devserver",
            LauncherSurface::ReadOnly => "readonly",
        }
    }
}

/// Single-page-app fallback for the launcher bundle, mirroring
/// [`serve_static`] but for [`LauncherAssets`]. Stateless: the launcher
/// always mounts at the devserver/library root `/`, so there is no
/// per-workspace prefix to inject. The index gets a
/// `<meta name="chan-launcher-surface">` hint so the SPA splits its capabilities
/// without a probe round-trip. `/api`/`/ws` misses still 404
/// rather than returning the SPA shell, so the launcher's `/api/library/*`
/// calls and the reserved namespace get JSON-style 404s.
pub async fn serve_launcher(uri: axum::http::Uri, surface: LauncherSurface) -> Response {
    let path = uri.path();
    if path.starts_with("/api") || path == "/ws" {
        return crate::error::err(StatusCode::NOT_FOUND, "not found".into());
    }
    let candidate = path.trim_start_matches('/');
    let is_index = candidate.is_empty() || candidate == "index.html";
    let candidate = if candidate.is_empty() {
        "index.html"
    } else {
        candidate
    };
    // The PWA manifest is generated, not a baked asset: it needs the
    // application/manifest+json type and must skip the immutable one-year cache
    // (unhashed, surface-varying), so serve it with SPA_CACHE_CONTROL like the
    // shell. Intercept before the asset lookup so it never falls through to the
    // SPA fallback (which would answer HTML for it).
    if candidate == "manifest.webmanifest" {
        return with_static_cache_headers(
            (
                [(
                    header::CONTENT_TYPE,
                    content_type_for("manifest.webmanifest"),
                )],
                LAUNCHER_MANIFEST,
            )
                .into_response(),
            true,
            "manifest.webmanifest",
        );
    }
    if let Some(file) = LauncherAssets::get(candidate) {
        let body = if is_index {
            inject_launcher_meta(&file.data, surface)
        } else {
            file.data.into_owned()
        };
        return with_static_cache_headers(
            ([(header::CONTENT_TYPE, content_type_for(candidate))], body).into_response(),
            is_index,
            candidate,
        );
    }
    // SPA fallback: client-side routes resolve to index.html.
    if let Some(file) = LauncherAssets::get("index.html") {
        let body = inject_launcher_meta(&file.data, surface);
        return with_static_cache_headers(
            ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response(),
            true,
            "index.html",
        );
    }
    (StatusCode::NOT_FOUND, LAUNCHER_NOT_BUILT).into_response()
}

/// Phone launcher assets share an origin with a listener whose bearer can
/// change, so no response from that origin may outlive this launch.
pub(crate) async fn serve_phone_launcher(
    uri: axum::http::Uri,
    surface: LauncherSurface,
) -> Response {
    let mut response = serve_launcher(uri, surface).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, SPA_CACHE_CONTROL);
    response
}

fn with_static_cache_headers(mut response: Response, spa_shell: bool, candidate: &str) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        if spa_shell {
            SPA_CACHE_CONTROL
        } else if candidate.starts_with(HASHED_ASSET_DIR) {
            ASSET_CACHE_CONTROL
        } else {
            UNHASHED_CACHE_CONTROL
        },
    );
    headers.insert(header::VARY, HOST_VARY);
    response
}

/// Inject the SPA's runtime hints as `<meta>` tags right after the
/// opening `<head>` so the frontend can read them synchronously at
/// boot:
///
///   - `<meta name="chan-prefix" content="<prefix>">` when `prefix`
///     is non-empty. The transport layer prepends it to fetch and
///     WebSocket URLs.
///   - `<meta name="chan-settings-disabled" content="1">` when
///     `settings_disabled` is true. `serve_static` passes
///     `AppState::settings_disabled`, which only a `--no-settings`
///     serve sets. The tag records that flag; the frontend greys or
///     hides no Settings control on it. The lockdown is
///     `tunnel_guard::settings_guard` answering 403 on the routes of
///     the workspace tenant's settings-write sub-router.
///   - `<meta name="chan-files" content="1">` when this tenant serves
///     the filesystem surface. A standalone terminal window then also
///     offers the file browser and the editor over the server's
///     filesystem; without the tag it stays terminals-only, which is
///     what a host with no usable home directory serves. The tenant is
///     the authority because it is the thing that either mounted that
///     surface or did not, and the SPA needs the answer before its
///     first render.
///   - `<meta name="chan-drafts" content="1">` when this tenant also
///     serves the per-library draft store. A separate tag rather than a
///     rider on `chan-files` because the store can fail to construct
///     (an unwritable state root, a store the capability root cannot
///     express as a wire path) while the file surface works, and an
///     advertised-but-dead capability would leave visible commands
///     404ing. Same authority and same before-first-render need.
///   - `<meta name="chan-webgl-renderer" content="1|0">` when a native
///     desktop supplied its WebKit renderer result: `0` when WebKit's
///     dma-buf renderer is off in the Linux AppImage, `1` otherwise.
///   - `<meta name="chan-gpu" content="1|0">` when a native desktop
///     supplied its GPU answer. On `0` the unnamed welcome keeps to its 2D
///     animations; `1` and no tag leave the page's renderer string to
///     decide.
///
/// No-op when no hint applies, or when `<head>` isn't found in
/// the document (returns the original bytes unchanged).
pub fn inject_chan_meta(
    html: &[u8],
    prefix: &str,
    settings_disabled: bool,
    files: bool,
    drafts: bool,
    webgl_renderer: Option<bool>,
    gpu_available: Option<bool>,
) -> Vec<u8> {
    if prefix.is_empty()
        && !settings_disabled
        && !files
        && !drafts
        && webgl_renderer.is_none()
        && gpu_available.is_none()
    {
        return html.to_vec();
    }
    splice_after_head(html, || {
        let mut insert = String::new();
        if !prefix.is_empty() {
            // Prefix is canonical (`/seg[/seg...]` with `[A-Za-z0-9-]+`
            // segments) so it cannot contain HTML-attribute-special bytes.
            insert.push_str(&format!("<meta name=\"chan-prefix\" content=\"{prefix}\">"));
        }
        if settings_disabled {
            insert.push_str("<meta name=\"chan-settings-disabled\" content=\"1\">");
        }
        if files {
            insert.push_str("<meta name=\"chan-files\" content=\"1\">");
        }
        if drafts {
            insert.push_str("<meta name=\"chan-drafts\" content=\"1\">");
        }
        if let Some(enabled) = webgl_renderer {
            insert.push_str(&format!(
                "<meta name=\"chan-webgl-renderer\" content=\"{}\">",
                u8::from(enabled)
            ));
        }
        if let Some(available) = gpu_available {
            insert.push_str(&format!(
                "<meta name=\"chan-gpu\" content=\"{}\">",
                u8::from(available)
            ));
        }
        insert
    })
}

/// Inject the launcher's runtime hints right after the opening `<head>`:
///
///   - `<meta name="chan-launcher-host-os" content="<family>">` always, so the
///     LOCAL machine card can show the host's OS icon. The value is the OS
///     family enum (`macos | windows | linux | other`), which carries no
///     HTML-attribute-special bytes.
///   - `<meta name="chan-launcher-surface" content="desktop|devserver|readonly">`
///     always, the single descriptor the SPA splits its capabilities on
///     (registry mutation, desktop bridge, self-managed windows).
///   - `<link rel="manifest" href="/manifest.webmanifest">` always, so an
///     installable surface (devserver loopback, https gateway) can be added to
///     the home screen / dock as a PWA.
///
/// No-op when `<head>` is absent (returns the original bytes).
fn inject_launcher_meta(html: &[u8], surface: LauncherSurface) -> Vec<u8> {
    splice_after_head(html, || {
        let (os, _pretty_name) = crate::devserver::detect_os();
        let mut insert = format!("<meta name=\"chan-launcher-host-os\" content=\"{os}\">");
        insert.push_str(&format!(
            "<meta name=\"chan-launcher-surface\" content=\"{}\">",
            surface.meta_value()
        ));
        // The PWA manifest link, on every launcher surface (the coherent install
        // targets are the fixed-port devserver loopback and the https gateway; the
        // ephemeral-port desktop loopback simply won't install coherently, which is
        // harmless). Root-absolute href: the launcher is always at the origin root.
        insert.push_str("<link rel=\"manifest\" href=\"/manifest.webmanifest\">");
        insert
    })
}

/// Splice the markup `insert` builds right after the opening `<head>`, or
/// return the page unchanged when there is no `<head>` (without building it).
fn splice_after_head(html: &[u8], insert: impl FnOnce() -> String) -> Vec<u8> {
    let needle = b"<head>";
    let Some(pos) = html.windows(needle.len()).position(|w| w == needle) else {
        return html.to_vec();
    };
    let insert = insert();
    let after_head = pos + needle.len();
    let mut out = Vec::with_capacity(html.len() + insert.len());
    out.extend_from_slice(&html[..after_head]);
    out.extend_from_slice(insert.as_bytes());
    out.extend_from_slice(&html[after_head..]);
    out
}

/// Conservative MIME map for SPA assets and workspace file responses:
/// hashed JS / CSS, source maps, fonts, images, browser-native media, and
/// well-known toplevel files. Falls back to
/// `application/octet-stream` so unknown extensions never get the
/// wrong type assigned.
pub fn content_type_for(path: &str) -> &'static str {
    let ext = match path.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => return "application/octet-stream",
    };
    match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "webmanifest" => "application/manifest+json",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "aif" | "aiff" => "audio/aiff",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn api_fallbacks_return_json_in_both_bundles() {
        use tower::ServiceExt;
        let state = crate::state::test_support::make_test_state(false);
        let cfg = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        let host = Arc::new(crate::WorkspaceHost::new(library, crate::route_builder()));
        for app in [
            crate::router(state.clone()),
            crate::terminal_router(state),
            crate::routes::launcher_router(host, None, None),
        ] {
            let response = app
                .oneshot(
                    axum::http::Request::get("/api/does-not-exist")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap(),
                r#"{"error":"not found"}"#
            );
        }
    }

    #[test]
    fn inject_chan_meta_inserts_prefix_after_head() {
        let html = b"<!doctype html><html><head><title>x</title></head></html>";
        let out = inject_chan_meta(html, "/foo", false, false, false, None, None);
        let s = std::str::from_utf8(&out).unwrap();
        assert!(s.contains("<head><meta name=\"chan-prefix\" content=\"/foo\"><title>"));
        assert!(!s.contains("chan-settings-disabled"));
    }

    #[test]
    fn inject_chan_meta_inserts_settings_disabled_after_head() {
        let html = b"<head><title>x</title></head>";
        let out = inject_chan_meta(html, "", true, false, false, None, None);
        let s = std::str::from_utf8(&out).unwrap();
        assert!(s.contains("<head><meta name=\"chan-settings-disabled\" content=\"1\"><title>"));
        assert!(!s.contains("chan-prefix"));
    }

    #[test]
    fn inject_chan_meta_combines_both_tags() {
        let html = b"<head><title>x</title></head>";
        let out = inject_chan_meta(html, "/foo", true, false, false, None, None);
        let s = std::str::from_utf8(&out).unwrap();
        // Prefix is injected first, settings-disabled second; both
        // sit immediately after the opening <head>.
        assert!(s.contains(
            "<head><meta name=\"chan-prefix\" content=\"/foo\">\
             <meta name=\"chan-settings-disabled\" content=\"1\"><title>"
        ));
    }

    #[test]
    fn inject_chan_meta_advertises_the_file_surface() {
        // A tenant that mounted the filesystem surface says so, and the SPA
        // reads it before its first render to decide whether a standalone
        // terminal window offers the file browser and the editor.
        let html = b"<head><title>x</title></head>";
        let out = inject_chan_meta(html, "", false, true, false, None, None);
        let s = std::str::from_utf8(&out).unwrap();
        assert!(s.contains("<head><meta name=\"chan-files\" content=\"1\"><title>"));
        // A tenant without it stays silent, which is what a host with no
        // usable home directory serves.
        let out = inject_chan_meta(html, "", false, false, false, None, None);
        let s = std::str::from_utf8(&out).unwrap();
        assert!(!s.contains("chan-files"));
    }

    #[test]
    fn inject_chan_meta_advertises_the_draft_store_beside_the_file_surface() {
        // Drafts carry their own tag: the store can fail to construct
        // while the file surface works, and the SPA gates the draft
        // commands on this answer before its first render.
        let html = b"<head><title>x</title></head>";
        let out = inject_chan_meta(html, "", false, true, true, None, None);
        let s = std::str::from_utf8(&out).unwrap();
        assert!(s.contains("<meta name=\"chan-files\" content=\"1\">"));
        assert!(s.contains("<meta name=\"chan-drafts\" content=\"1\">"));
        // Files without drafts: the degraded-store posture.
        let out = inject_chan_meta(html, "", false, true, false, None, None);
        let s = std::str::from_utf8(&out).unwrap();
        assert!(s.contains("chan-files"));
        assert!(!s.contains("chan-drafts"));
    }

    #[test]
    fn inject_chan_meta_carries_both_renderer_signal_values() {
        let html = b"<head><title>x</title></head>";
        let webgl = inject_chan_meta(html, "", false, false, false, Some(true), None);
        let webgl = std::str::from_utf8(&webgl).unwrap();
        assert!(webgl.contains("<head><meta name=\"chan-webgl-renderer\" content=\"1\"><title>"));

        let dom = inject_chan_meta(html, "", false, false, false, Some(false), None);
        let dom = std::str::from_utf8(&dom).unwrap();
        assert!(dom.contains("<head><meta name=\"chan-webgl-renderer\" content=\"0\"><title>"));
    }

    #[test]
    fn renderer_query_uses_the_desktop_appended_value() {
        let uri: axum::http::Uri = "/index.html?chan-renderer=dom&x=1&chan-renderer=webgl"
            .parse()
            .unwrap();
        assert_eq!(webgl_renderer_hint(&uri), Some(true));

        let uri: axum::http::Uri = "/index.html?chan-renderer=unknown".parse().unwrap();
        assert_eq!(webgl_renderer_hint(&uri), None);
    }

    #[test]
    fn gpu_query_uses_the_last_recognized_desktop_value() {
        let uri: axum::http::Uri = "/index.html?chan-gpu=0&x=1&chan-gpu=invalid&chan-gpu=1"
            .parse()
            .unwrap();
        assert_eq!(gpu_hint(&uri), Some(true));
        let uri: axum::http::Uri = "/index.html?chan-gpu=1&chan-gpu=0".parse().unwrap();
        assert_eq!(gpu_hint(&uri), Some(false));
        let uri: axum::http::Uri = "/index.html?chan-gpu=invalid".parse().unwrap();
        assert_eq!(gpu_hint(&uri), None);
    }

    #[test]
    fn gpu_hint_alone_stamps_both_values() {
        let html = b"<head><title>x</title></head>";
        for (hint, value) in [(Some(true), "1"), (Some(false), "0")] {
            let out = inject_chan_meta(html, "", false, false, false, None, hint);
            let body = std::str::from_utf8(&out).unwrap();
            assert!(
                body.contains(&format!("<meta name=\"chan-gpu\" content=\"{value}\">")),
                "{body}"
            );
            assert!(!body.contains("chan-webgl-renderer"));
        }
        assert_eq!(
            inject_chan_meta(html, "", false, false, false, None, None),
            html
        );
    }

    #[tokio::test]
    async fn served_shell_carries_the_tenant_prefix() {
        use axum::body::to_bytes;

        let mut state = crate::state::test_support::make_test_state(false);
        Arc::get_mut(&mut state).unwrap().prefix = Arc::from("/tenant-prefix-proof");
        let embedded = WebAssets::get("index.html").is_some();
        for uri in ["/", "/index.html", "/client/route"] {
            let response = serve_static(State(state.clone()), uri.parse().unwrap()).await;
            let status = response.status();
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            // Clean Rust-only checkouts have no SPA bundle. Pin the refusal
            // there and exercise injection when the frontend is available.
            if !embedded {
                eprintln!("prefix injection not exercised: frontend bundle unavailable ({uri})");
                assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
                assert_eq!(
                    body,
                    "frontend bundle not built; run `cd web && npm install && npm run build`"
                );
                continue;
            }
            eprintln!("prefix injection exercised: {uri}");
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(
                body.matches("<meta name=\"chan-prefix\"").count(),
                1,
                "{uri}"
            );
            assert!(
                body.contains("<meta name=\"chan-prefix\" content=\"/tenant-prefix-proof\">"),
                "{uri}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn served_shell_carries_the_desktop_renderer_signal() {
        use axum::body::to_bytes;

        let state = crate::state::test_support::make_test_state(false);
        // The Rust tests run before the frontend bundle is built, so a clean
        // checkout has no embedded shell for this handler to serve. Assert the
        // injection where the bundle exists and the absent-bundle answer where
        // it does not, so neither arm passes without asserting something. A
        // real server serving a real shell is covered by
        // `scripts/e2e/browser-smoke`.
        let embedded = WebAssets::get("index.html").is_some();
        for (uri, expected) in [
            (
                "/index.html?chan-renderer=webgl",
                "<meta name=\"chan-webgl-renderer\" content=\"1\">",
            ),
            (
                "/client/route?chan-renderer=dom",
                "<meta name=\"chan-webgl-renderer\" content=\"0\">",
            ),
        ] {
            let response = serve_static(State(state.clone()), uri.parse().unwrap()).await;
            if !embedded {
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
                continue;
            }
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            assert!(
                body.contains(expected),
                "{uri} served no {expected}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn served_shell_carries_gpu_hint_on_index_and_fallback() {
        use axum::body::to_bytes;

        let state = crate::state::test_support::make_test_state(false);
        let embedded = WebAssets::get("index.html").is_some();
        for (uri, value) in [
            ("/index.html?chan-gpu=1", Some("1")),
            ("/client/route?chan-gpu=0", Some("0")),
            ("/index.html", None),
        ] {
            let response = serve_static(State(state.clone()), uri.parse().unwrap()).await;
            if !embedded {
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
                continue;
            }
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            match value {
                Some(value) => assert!(
                    body.contains(&format!("<meta name=\"chan-gpu\" content=\"{value}\">")),
                    "{uri}: {body}"
                ),
                None => assert!(!body.contains("name=\"chan-gpu\""), "{uri}: {body}"),
            }
        }
    }

    #[test]
    fn inject_chan_meta_noop_when_nothing_set() {
        let html = b"<head></head>";
        let out = inject_chan_meta(html, "", false, false, false, None, None);
        assert_eq!(out, html);
    }

    #[test]
    fn inject_chan_meta_noop_when_head_missing() {
        let html = b"<html></html>";
        let out = inject_chan_meta(html, "/foo", true, false, false, None, None);
        assert_eq!(out, html);
    }

    #[test]
    fn inject_launcher_meta_advertises_the_surface_descriptor() {
        let html = b"<head><title>x</title></head>";
        let desktop =
            String::from_utf8(inject_launcher_meta(html, LauncherSurface::Desktop)).unwrap();
        assert!(desktop.contains("<meta name=\"chan-launcher-surface\" content=\"desktop\">"));
        // The host-os meta is always present.
        assert!(desktop.contains("chan-launcher-host-os"));

        let devserver =
            String::from_utf8(inject_launcher_meta(html, LauncherSurface::Devserver)).unwrap();
        assert!(devserver.contains("<meta name=\"chan-launcher-surface\" content=\"devserver\">"));

        let readonly =
            String::from_utf8(inject_launcher_meta(html, LauncherSurface::ReadOnly)).unwrap();
        assert!(readonly.contains("<meta name=\"chan-launcher-surface\" content=\"readonly\">"));

        // Every surface links the PWA manifest.
        assert!(desktop.contains(r#"<link rel="manifest" href="/manifest.webmanifest">"#));
        assert!(devserver.contains(r#"<link rel="manifest" href="/manifest.webmanifest">"#));
        assert!(readonly.contains(r#"<link rel="manifest" href="/manifest.webmanifest">"#));
    }

    #[test]
    fn content_type_for_maps_webmanifest() {
        assert_eq!(
            content_type_for("manifest.webmanifest"),
            "application/manifest+json"
        );
    }

    #[test]
    fn content_type_for_maps_audio_case_insensitively() {
        for (path, expected) in [
            ("TRACK.MP3", "audio/mpeg"),
            ("TRACK.WAV", "audio/wav"),
            ("TRACK.AIF", "audio/aiff"),
            ("TRACK.AIFF", "audio/aiff"),
            ("TRACK.OGG", "audio/ogg"),
        ] {
            assert_eq!(content_type_for(path), expected, "{path}");
        }
    }

    #[test]
    fn content_type_for_maps_webp_avif_and_bmp_case_insensitively() {
        for (path, expected) in [
            ("shot.webp", "image/webp"),
            ("SHOT.WEBP", "image/webp"),
            ("shot.avif", "image/avif"),
            ("SHOT.AVIF", "image/avif"),
            ("shot.bmp", "image/bmp"),
            ("SHOT.BMP", "image/bmp"),
        ] {
            assert_eq!(content_type_for(path), expected, "{path}");
        }
    }

    #[tokio::test]
    async fn serve_launcher_serves_the_pwa_manifest() {
        let uri: axum::http::Uri = "/manifest.webmanifest".parse().unwrap();
        let resp = serve_launcher(uri, LauncherSurface::Devserver).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "application/manifest+json"
        );
        // Not the immutable asset cache: the manifest is unhashed + surface-varying.
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL),
            Some(&SPA_CACHE_CONTROL)
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["scope"], "/");
        assert_eq!(v["start_url"], "/");
        assert_eq!(v["icons"][0]["src"], "/icon-192.png");
        assert_eq!(v["icons"][1]["src"], "/icon-512.png");
    }

    #[tokio::test]
    async fn phone_launcher_assets_are_not_cached() {
        let manifest = "/manifest.webmanifest".parse().unwrap();
        let response = serve_phone_launcher(manifest, LauncherSurface::Desktop).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&SPA_CACHE_CONTROL)
        );

        let asset = LauncherAssets::iter()
            .find(|name| name.starts_with(HASHED_ASSET_DIR))
            .map(|name| format!("/{name}"));
        if let Some(asset) = asset {
            let uri = asset.parse().unwrap();
            let desktop = serve_launcher(uri, LauncherSurface::Desktop).await;
            assert_eq!(
                desktop.headers().get(header::CACHE_CONTROL),
                Some(&ASSET_CACHE_CONTROL)
            );
            let uri = asset.parse().unwrap();
            let phone = serve_phone_launcher(uri, LauncherSurface::Desktop).await;
            assert_eq!(phone.status(), StatusCode::OK);
            assert_eq!(
                phone.headers().get(header::CACHE_CONTROL),
                Some(&SPA_CACHE_CONTROL)
            );
        }
    }

    #[tokio::test]
    async fn serve_launcher_names_the_build_recipe_when_the_bundle_is_missing() {
        use axum::body::to_bytes;

        let uri: axum::http::Uri = "/".parse().unwrap();
        let resp = serve_launcher(uri, LauncherSurface::Devserver).await;
        let status = resp.status();
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        // A tree that has built the launcher serves the shell instead, so the
        // refusal is pinned only where the bundle is absent (the gate's
        // `cargo test` runs before any frontend build).
        if LauncherAssets::get("index.html").is_some() {
            eprintln!("launcher refusal not exercised: launcher bundle available");
            assert_eq!(status, StatusCode::OK);
            return;
        }
        assert_eq!(status, StatusCode::NOT_FOUND);
        // `web-launcher/` is build output with no package.json, so the one
        // command that works from a fresh clone is the make recipe, which
        // runs the npm install and the workspace-scoped build from `web/`.
        assert_eq!(body, "launcher bundle not built; run `make web-launcher`");
    }

    #[test]
    fn launcher_not_built_hint_names_a_makefile_recipe() {
        // The handler test above reaches the 404 only on a tree without the
        // launcher bundle; this one pins the body on every tree and ties the
        // command it names to a target the repository Makefile defines.
        assert!(
            LAUNCHER_NOT_BUILT.ends_with("run `make web-launcher`"),
            "hint does not name `make web-launcher`: {LAUNCHER_NOT_BUILT}"
        );
        let makefile = include_str!("../../../Makefile");
        assert!(
            makefile.lines().any(|l| l.starts_with("web-launcher:")),
            "the Makefile defines no `web-launcher:` target, so the hint names a command that fails"
        );
    }

    #[test]
    fn static_cache_headers_do_not_store_spa_shell() {
        let response = with_static_cache_headers("ok".into_response(), true, "index.html");
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&SPA_CACHE_CONTROL)
        );
        assert_eq!(response.headers().get(header::VARY), Some(&HOST_VARY));
    }

    #[test]
    fn static_cache_headers_allow_immutable_assets() {
        let response =
            with_static_cache_headers("ok".into_response(), false, "assets/index-D3fa71b2.js");
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&ASSET_CACHE_CONTROL)
        );
        assert_eq!(response.headers().get(header::VARY), Some(&HOST_VARY));
    }

    // A file served under a stable name can change on upgrade, so it must
    // not be pinned in the browser cache for a year.
    #[test]
    fn static_cache_headers_revalidate_unhashed_files() {
        for candidate in ["icon-192.png", "favicon.ico", "static/matrix/font.png"] {
            let response = with_static_cache_headers("ok".into_response(), false, candidate);
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL),
                Some(&UNHASHED_CACHE_CONTROL),
                "{candidate}"
            );
        }
    }

    #[test]
    fn font_content_type_for_woff2() {
        // The terminal's Source Code Pro face rides the SPA bundle as a
        // vite-hashed asset, so it reaches the browser through the same
        // `serve_static` path as every other asset. A wrong content type
        // here is a silently unstyled terminal, not a visible failure.
        assert_eq!(
            content_type_for("SourceCodePro-Regular-D3fa71b2.woff2"),
            "font/woff2"
        );
    }
}
