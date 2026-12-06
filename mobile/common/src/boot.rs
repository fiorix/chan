//! Shared mobile boot for the embedded loopback stack and single WebView.

use std::sync::{Arc, Mutex};

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

use crate::config::ConfigStore;
use crate::embedded;
use crate::AppState;

#[cfg(feature = "diagnostic-log")]
const LAUNCHER_FIRST_PAINT_SCRIPT: &str = r#"(function () {
  if (location.hostname !== '127.0.0.1' || !window.PerformanceObserver ||
      !PerformanceObserver.supportedEntryTypes.includes('paint')) return;
  var observer = new PerformanceObserver(function (list) {
    for (var entry of list.getEntries()) {
      if (entry.name !== 'first-paint') continue;
      observer.disconnect();
      var invoke = window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke;
      if (invoke) invoke('native_vocabulary', { firstPaintMs: Math.round(entry.startTime) }).catch(function () {});
      break;
    }
  });
  observer.observe({ type: 'paint', buffered: true });
})();"#;

/// Run a mobile app with the calling platform crate's generated context.
/// The adapter is installed before setup starts native transport or WebView work.
/// Call `chan_workspace::paths::set_app_data_dir` before `run`: the config
/// store resolves its root before the platform factory runs.
pub fn run(
    context: tauri::Context<tauri::Wry>,
    platform_factory: impl FnOnce(tauri::AppHandle) -> Arc<dyn crate::MobilePlatform> + Send + 'static,
) {
    chan_tls::install_default_provider();
    crate::init_tracing();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "chan-mobile starting");
    let store = Arc::new(Mutex::new(
        ConfigStore::new().expect("failed to init config store"),
    ));
    let state = Arc::new(AppState::with_store(store));
    let state_for_setup = Arc::clone(&state);
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .on_page_load(|webview, payload| {
            if webview.label() == "main" {
                #[cfg(feature = "diagnostic-log")]
                match payload.event() {
                    tauri::webview::PageLoadEvent::Started => {
                        crate::timing::mark("webview.page_load.start");
                    }
                    tauri::webview::PageLoadEvent::Finished => {
                        crate::timing::mark("webview.page_load.finish");
                    }
                }
            }
            crate::on_main_page_load(webview, payload.event(), payload.url());
        })
        .setup(move |app| {
            let platform = platform_factory(app.handle().clone());
            tracing::info!(build = platform.build_id(), "mobile platform starting");
            crate::platform::install_global(Arc::clone(&platform))
                .map_err(std::io::Error::other)?;
            state_for_setup
                .platform
                .set(platform)
                .map_err(|_| std::io::Error::other("mobile platform initialized more than once"))?;
            let key_dir = state_for_setup.store.lock().unwrap().wireguard_dir();
            crate::wireguard_keys::exclude_from_backup(&key_dir);
            let fabric = tauri::async_runtime::block_on(crate::wireguard::Fabric::bind_for_mobile())
                .map_err(std::io::Error::other)?;
            let prepared = {
                let mut store = state_for_setup.store.lock().unwrap();
                let mut config = store.get()?;
                let mut changed = false;
                let prepared = config.gateways.iter_mut().map(|gateway| {
                    let prepared = crate::wireguard::prepare(gateway);
                    changed |= gateway.wireguard_protection != prepared.protection;
                    gateway.wireguard_protection = prepared.protection.clone();
                    (gateway.clone(), prepared)
                }).collect::<Vec<_>>();
                for (_, prepared) in &prepared { prepared.validate().map_err(std::io::Error::other)?; }
                if changed { store.save(&config)?; }
                prepared
            };
            for (_, prepared) in &prepared {
                fabric.protect(&prepared.protection).map_err(std::io::Error::other)?;
            }
            fabric.install_native_proxy().map_err(std::io::Error::other)?;
            let capability = state_for_setup
                .platform()
                .and_then(|platform| platform.install_webview_proxy(fabric.address()));
            if let Err(reason) = &capability { tracing::warn!(%reason, "WireGuard WebView routing unavailable"); }
            fabric.set_capability(capability);
            for (gateway, prepared) in prepared {
                fabric.reconcile(&gateway, prepared).map_err(std::io::Error::other)?;
            }
            tauri::async_runtime::block_on(fabric.settled()).map_err(std::io::Error::other)?;
            let _ = state_for_setup.gateway_manager.fabric.set(fabric);
            let app_for_invalidate = app.handle().clone();
            let _ = state_for_setup.gateway_manager.transport_invalidate.set(Arc::new(move |id| {
                let state = app_for_invalidate.state::<Arc<AppState>>();
                crate::wireguard::invalidate_native(&app_for_invalidate, &state, id);
            }));

            let registry_deps = embedded::RegistryDeps {
                config_store: Arc::clone(&state_for_setup.store),
                devserver_remove_hook: Arc::clone(&state_for_setup.devserver_remove_hook),
                gateway_remove_hook: Arc::clone(&state_for_setup.gateway_remove_hook),
                gateway_manager: Arc::clone(&state_for_setup.gateway_manager),
                devserver_conns: Arc::clone(&state_for_setup.devservers),
                devserver_connecting: Arc::clone(&state_for_setup.devserver_connecting),
                devserver_feed: Arc::clone(&state_for_setup.devserver_feed),
                server_config_hook: crate::terminal_opacity::config_hook(app.handle().clone()),
            };
            let server =
                tauri::async_runtime::block_on(embedded::EmbeddedServer::start(registry_deps))
                    .map_err(std::io::Error::other)?;
            if state_for_setup.embedded.set(server).is_err() {
                tracing::warn!("embedded local server initialized more than once");
            }
            // The launcher's commands go to its exact origin alone; no static
            // capability names a loopback port.
            if let Some(embedded) = state_for_setup.embedded() {
                if let Err(error) = crate::runtime_capability::mint_launcher_origin_grant(
                    app.handle(),
                    embedded.addr(),
                ) {
                    tracing::error!(%error, "the launcher's origin was not granted its commands");
                }
            }
            // Install the connected-devserver feed source so the launcher
            // merges remote windows + workspaces, mirroring desktop setup.
            if let Some(embedded) = state_for_setup.embedded() {
                let feed = Arc::clone(&state_for_setup.devserver_feed);
                embedded.install_devserver_feed(feed);
            }
            // Fill the registry's remove hook now that the AppHandle
            // exists: the launcher's HTTP DELETE then reaps a live
            // devserver's connection. The closure holds only the AppHandle
            // (no Arc cycle) and resolves the AppState from it at call time.
            let app_for_teardown = app.handle().clone();
            let _ = state_for_setup.devserver_remove_hook.set(Arc::new(
                move |id: &str| {
                    let app = app_for_teardown.clone();
                    let id = id.to_string();
                    tauri::async_runtime::spawn(async move {
                        let state = Arc::clone(&app.state::<Arc<AppState>>());
                        crate::disconnect_devserver(&app, &state, &id).await;
                    })
                },
            ));
            // The roster poll's node-move handling fires this after tearing
            // the old managed connection down: the row re-enters the normal
            // connect flow with a fresh authenticated entry.
            let app_for_reconnect = app.handle().clone();
            let _ = state_for_setup
                .devserver_reconnect_hook
                .set(Arc::new(move |id: &str| {
                    let app = app_for_reconnect.clone();
                    let id = id.to_string();
                    tauri::async_runtime::spawn(async move {
                        let state = Arc::clone(&app.state::<Arc<AppState>>());
                        if crate::gateway::parse_synthesized_id(&id).is_none() {
                            tracing::warn!(devserver = %id, "reconnect hook fired for a non-gateway row");
                            return;
                        }
                        if let Err(e) =
                            crate::connect_devserver(app, state, id.clone()).await
                        {
                            tracing::warn!(devserver = %id, error = %e, "reconnect after a proxy node move failed");
                        }
                    });
                }));
            // A direct devserver's poll fires this when the devserver rejects
            // the phone's token: a notice names the cause and the row
            // disconnects, so the connect after the edit uses the new token.
            let app_for_rejection = app.handle().clone();
            let _ = state_for_setup.devserver_token_rejected_hook.set(Arc::new(
                move |id: &str, message: &str| {
                    let app = app_for_rejection.clone();
                    let id = id.to_string();
                    let message = message.to_string();
                    tauri::async_runtime::spawn(async move {
                        let state = Arc::clone(&app.state::<Arc<AppState>>());
                        crate::reject_direct_devserver_token(&app, &state, &id, &message).await;
                    });
                },
            ));
            // The gateway analogue: the launcher's HTTP DELETE runs the
            // full cascade (poll stop, rostered-connection teardown, roster
            // drop). The registry's remove already dropped the config row,
            // so the cascade only reaps runtime state.
            let app_for_gw_remove = app.handle().clone();
            let _ = state_for_setup.gateway_remove_hook.set(Arc::new(
                move |id: &str| {
                    let app = app_for_gw_remove.clone();
                    let id = id.to_string();
                    let state = Arc::clone(&app.state::<Arc<AppState>>());
                    tauri::async_runtime::spawn(async move {
                        crate::gateway::cascade_disconnect(
                            &app,
                            &state,
                            &id,
                            crate::gateway::CascadeReason::Removed,
                        )
                        .await;
                    });
                },
            ));
            match tauri::async_runtime::block_on(
                crate::mobile_auth::restart_listeners(app.handle(), &state_for_setup),
            ) {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(%error, "mobile listeners are not proved at boot");
                }
            }
            // A pending WebView cache clean-up holds main on a native page:
            // the launcher opens only once the clear is done.
            let clear_cache = crate::webview_cache::clear_pending(
                &state_for_setup,
                state_for_setup.platform().map_err(std::io::Error::other)?,
            );
            let url = if clear_cache {
                crate::webview_cache::starting_url()
            } else {
                boot_page_url(&state_for_setup).map_err(std::io::Error::other)?
            };
            let (build_url, native_page) = main_build_target(&url);
            let builder =
                WebviewWindowBuilder::new(app.handle(), "main", WebviewUrl::External(build_url))
                    .title("Chan");
            #[cfg(feature = "diagnostic-log")]
            let builder = builder.initialization_script(LAUNCHER_FIRST_PAINT_SCRIPT);
            // iOS stacks a previous/next/Done bar on the software keyboard.
            // The terminal's key bar and the editor's keyboard bar carry
            // their own hide-keyboard key, so the system bar only costs
            // height: build the webview with no accessory view at all.
            #[cfg(target_os = "ios")]
            let builder = builder.with_input_accessory_view_builder(|_| None);
            // WKWebView cancels an `<a download>` unless the app names its
            // file: save each under the app's temporary directory and offer
            // the finished file through the share sheet.
            #[cfg(target_os = "ios")]
            let builder = {
                let downloads =
                    crate::downloads::Downloads::new(std::env::temp_dir().join("downloads"));
                builder.on_download(move |webview, event| {
                    crate::downloads::on_download(&downloads, webview, event)
                })
            };
            let main = builder.build()?;
            if let Some(page) = native_page {
                main.navigate(page)?;
            }
            let unavailable = !clear_cache && url.scheme() == "data";
            *state_for_setup.main_url.lock().unwrap() = Some(url);
            if unavailable {
                crate::mobile_auth::schedule_listener_recovery(app.handle());
            }
            state_for_setup.platform().map_err(std::io::Error::other)?.on_main_webview_ready();
            // Reconnect enabled gateways from the last run. Never opens a
            // browser: PAT-less rows park as sign-in required until the
            // user taps Connect.
            crate::gateway::autoconnect_enabled_gateways(
                app.handle(),
                &state_for_setup,
            );
            // Hand the auth leg the app handle its bridge opens navigate
            // through, and start the lifecycle observer that suspends
            // and resyncs the roster across background/foreground.
            crate::mobile_auth::stash_mobile_app_handle(app.handle());
            state_for_setup
                .platform()
                .map_err(std::io::Error::other)?
                .install_lifecycle_observer()
                .map_err(std::io::Error::other)?;
            // Spawn the window-ops consumer now that the AppHandle exists:
            // it owns the bridge receiver and turns lifecycle requests
            // (gateway connect/disconnect, devserver ops) into action.
            // Without it every bridge op sits unread while its handler
            // awaits a reply forever. The task lives until the channel
            // closes at exit.
            if let Some(rx) = state_for_setup
                .embedded()
                .and_then(|e| e.take_window_ops_rx())
            {
                let app_for_ops = app.handle().clone();
                let state_for_ops = Arc::clone(&state_for_setup);
                tauri::async_runtime::spawn(crate::window_ops::run(
                    app_for_ops,
                    state_for_ops,
                    rx,
                ));
            }
            if clear_cache {
                crate::webview_cache::start_clear(
                    app.handle(),
                    state_for_setup.platform().map_err(std::io::Error::other)?,
                    crate::webview_cache::CLEAR_TIMEOUT,
                );
            }
            Ok(())
        })
        .invoke_handler(crate::app_invoke_handler())
        .build(context)
        .expect("error building tauri application");
    app.run(|_app, _event| {
        // The platform owns process lifecycle and foreground delivery.
    });
}

/// What `"main"` is built on, and the native page it then navigates to, for
/// boot's first page `url`. Tauri builds no webview on a `data:` URL without
/// its `webview-data-url` feature, and navigates to one, so a native page
/// is opened by building `"main"` blank and navigating there.
fn main_build_target(url: &url::Url) -> (url::Url, Option<url::Url>) {
    if url.scheme() == "data" {
        let blank = "about:blank".parse().expect("about:blank parses");
        (blank, Some(url.clone()))
    } else {
        (url.clone(), None)
    }
}

/// Open on `"main"` what boot opens once the WebView cache clean-up is done
/// ([`crate::webview_cache`]): the launcher, or the native Computers page and
/// the listener recovery while the listeners are not proved.
pub(crate) fn open_main_after_clear<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    main: &tauri::WebviewWindow<R>,
) {
    match boot_page_url(state) {
        Ok(url) if url.scheme() != "data" => {
            if let Err(error) = crate::mobile_auth::navigate_main_to_launcher(main, state) {
                tracing::warn!(%error, "opening the launcher after the cache clean-up failed");
            }
        }
        _ => {
            crate::show_computers_unavailable(main, state);
            crate::mobile_auth::schedule_listener_recovery(app);
        }
    }
}

fn boot_page_url(state: &AppState) -> Result<url::Url, String> {
    if state
        .listeners_proved
        .load(std::sync::atomic::Ordering::Acquire)
        && state.gateway_manager.fabric.get().is_some()
        && state
            .embedded()
            .is_some_and(|server| server.listener_started())
    {
        crate::mobile_auth::mobile_launcher_url(state)
    } else {
        state
            .computers_error_page
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(crate::computers_unavailable_url())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Boot hands every page-load event of the WebView to the page hooks, the
    /// starts included: a start retires the page it replaces, so a launcher
    /// that a page script navigates away stops taking notices. The mock
    /// runtime cannot run boot, so the call is pinned as the hook's last
    /// statement, outside any filter.
    #[test]
    fn boot_hands_every_page_load_event_to_the_page_hooks() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let hook = BOOT_RS
            .split_once(".on_page_load(|webview, payload| {")
            .expect("boot installs a page-load hook")
            .1;
        let hook = &hook[..hook.find(".setup(").expect("setup follows")];
        assert!(
            hook.ends_with(
                "\n            crate::on_main_page_load(webview, payload.event(), payload.url());\n        })\n        "
            ),
            "the hook ends by running the page hooks for every event: {hook}"
        );
    }

    /// Boot grants the launcher's commands to the embedded server's origin
    /// once it is bound and before the listeners are proved and the main
    /// webview is built. The mock runtime cannot run boot, so the order is
    /// pinned on the source.
    #[test]
    fn boot_grants_the_launchers_origin_before_any_page() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let start = setup
            .find("EmbeddedServer::start(")
            .expect("boot starts the server");
        let grant = setup
            .find("runtime_capability::mint_launcher_origin_grant(")
            .expect("boot grants the launcher's origin");
        let prove = setup
            .find("restart_listeners(")
            .expect("boot proves the listeners");
        let main = setup
            .find("WebviewWindowBuilder::new(")
            .expect("boot builds main");
        assert!(start < grant && grant < prove && prove < main);
    }

    /// Boot keeps the WireGuard key directory out of device backups at each
    /// start, once the platform is installed, which also covers keys an
    /// older build wrote. The mock runtime cannot run boot, so the call is
    /// pinned on the source.
    #[test]
    fn boot_excludes_the_key_directory_from_backups_at_each_start() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let install = setup
            .find("crate::platform::install_global(")
            .expect("boot installs the platform");
        let exclude = setup
            .find("crate::wireguard_keys::exclude_from_backup(")
            .expect("boot excludes the key directory from backups");
        assert!(install < exclude);
    }

    /// Tauri builds no webview on a `data:` URL without its
    /// `webview-data-url` feature: the build fails, and boot with it. So boot,
    /// which opens the native Computers page while the listeners are not
    /// proved, builds `"main"` blank and then navigates it there. The mock
    /// runtime cannot run boot, so the order is pinned on the source.
    #[test]
    fn boot_builds_main_blank_for_a_native_page() {
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let refused = WebviewWindowBuilder::new(
            &app,
            "refused",
            WebviewUrl::External(crate::computers_unavailable_url()),
        )
        .build();
        assert!(
            refused.is_err(),
            "Tauri builds on a data: URL now; the blank build can go"
        );
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let target = setup
            .find("let (build_url, native_page) = main_build_target(&url);")
            .expect("boot picks what main is built on");
        let build = setup
            .find("WebviewUrl::External(build_url)")
            .expect("main is built on it");
        let built = setup
            .find("let main = builder.build()?;")
            .expect("boot keeps the window it built");
        let navigate = setup
            .find("main.navigate(page)?;")
            .expect("then navigates it to the native page");
        assert!(target < build && build < built && built < navigate);
    }

    /// Only a native page is built blank, and the blank window then shows it.
    #[test]
    fn main_is_built_blank_only_for_a_native_page() {
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let page = crate::computers_unavailable_url();
        let (build_url, native_page) = main_build_target(&page);
        assert_eq!(build_url.as_str(), "about:blank");
        let main = WebviewWindowBuilder::new(&app, "main", WebviewUrl::External(build_url))
            .build()
            .expect("a blank main builds");
        main.navigate(native_page.expect("then the native page"))
            .unwrap();
        assert_eq!(main.url().unwrap(), page);
        let launcher: url::Url = "http://127.0.0.1:8471/?t=tok".parse().unwrap();
        assert_eq!(main_build_target(&launcher), (launcher.clone(), None));
    }

    /// While the one-time WebView cache clean-up is pending, boot builds
    /// main on the native starting page, leaves the listener recovery to the
    /// clean-up's end, and starts the clear only after its setup is done.
    /// The mock runtime cannot run boot, so the order is pinned on the source.
    #[test]
    fn boot_holds_the_launcher_until_the_cache_clean_up() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let pending = setup
            .find("let clear_cache = crate::webview_cache::clear_pending(\n                &state_for_setup,")
            .expect("boot asks whether the clean-up is pending");
        let page = setup
            .find("crate::webview_cache::starting_url()")
            .expect("boot opens the starting page while it is");
        let main = setup.find("WebviewWindowBuilder::new(").unwrap();
        let recovery = setup
            .find("let unavailable = !clear_cache && url.scheme() == \"data\";")
            .expect("the clean-up's end, not boot, schedules recovery");
        let clear = setup
            .find("if clear_cache {\n                crate::webview_cache::start_clear(")
            .expect("boot starts the clear when it is pending");
        let end = setup.rfind("Ok(())").unwrap();
        assert!(
            pending < page && page < main && main < recovery && recovery < clear && clear < end
        );
    }

    /// On iOS boot builds main with the download hook, so WebKit saves an
    /// `<a download>` under the app's temporary directory rather than
    /// cancelling it. The mock runtime cannot run boot, so the hook is
    /// pinned on the source: iOS only, on main's builder, before it builds.
    #[test]
    fn boot_hands_mains_downloads_to_the_download_hook_on_ios() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let main = setup.find("WebviewWindowBuilder::new(").unwrap();
        let hook = setup
            .find(concat!(
                "#[cfg(target_os = \"ios\")]\n",
                "            let builder = {\n",
                "                let downloads =\n",
                "                    crate::downloads::Downloads::new(std::env::temp_dir().join(\"downloads\"));\n",
                "                builder.on_download(move |webview, event| {\n",
                "                    crate::downloads::on_download(&downloads, webview, event)\n",
            ))
            .expect("boot installs the download hook on iOS");
        let build = setup.find("let main = builder.build()?;").unwrap();
        assert!(main < hook && hook < build);
    }

    #[tokio::test]
    async fn boot_stays_on_native_page_until_listener_proof_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();

        assert_eq!(boot_page_url(&state).unwrap().scheme(), "data");
        assert!(state
            .computers_error_page
            .load(std::sync::atomic::Ordering::Acquire));
        state
            .listeners_proved
            .store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(boot_page_url(&state).unwrap().scheme(), "data");
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        state
            .listeners_proved
            .store(false, std::sync::atomic::Ordering::Release);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        fabric.queue_proxy_probe_for_test(Ok(true));
        crate::mobile_auth::restart_listeners(app.handle(), &state)
            .await
            .unwrap();
        assert_eq!(
            boot_page_url(&state).unwrap(),
            crate::mobile_auth::mobile_launcher_url(&state).unwrap()
        );
    }
}
