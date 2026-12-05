//! Android operations and callbacks for the shared mobile runtime.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};

use chan_mobile::{AccessGuard, GatewayAttempt, MobileAuthOutcome, MobilePlatform, StoredPat};
use jni::objects::{JClass, JString, JValue};
use jni::sys::{jboolean, jlong, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use tokio::sync::watch;

use crate::cookies::CookieRequests;
use crate::native::{Native, NATIVE_WAIT};

static PLATFORM: OnceLock<Arc<AndroidPlatform>> = OnceLock::new();

struct SignIn {
    id: i64,
    gateway: String,
    attempt: Arc<GatewayAttempt>,
}

pub(crate) struct AndroidPlatform {
    app: tauri::AppHandle,
    native: Arc<Native>,
    signin: Mutex<Option<SignIn>>,
    cookies: CookieRequests,
}

impl AndroidPlatform {
    pub(crate) fn install(app: tauri::AppHandle, native: Arc<Native>) -> Arc<Self> {
        let platform = Arc::new(Self {
            app,
            native,
            signin: Mutex::new(None),
            cookies: CookieRequests::default(),
        });
        assert!(
            PLATFORM.set(Arc::clone(&platform)).is_ok(),
            "Android platform initialized twice"
        );
        platform
    }

    fn finish_signin(&self, id: i64) {
        let Ok(mut slot) = self.signin.lock() else {
            return;
        };
        if slot.as_ref().is_none_or(|slot| slot.id != id) {
            return;
        }
        slot.take();
        drop(slot);
        let native = Arc::clone(&self.native);
        let _ = self.native.post(move |env| {
            let _ = native.bridge(env, "finishSignIn", "(J)V", &[JValue::Long(id)]);
        });
    }

    fn settle(&self, id: i64, outcome: MobileAuthOutcome) {
        let current = {
            let Ok(slot) = self.signin.lock() else {
                return;
            };
            slot.as_ref()
                .filter(|slot| slot.id == id)
                .map(|slot| (slot.gateway.clone(), Arc::clone(&slot.attempt)))
        };
        if let Some((gateway, attempt)) = current {
            if chan_mobile::signin_attempt_is_current(&gateway, &attempt) {
                // Synchronous classify/take preserves Java's FIFO callback order.
                chan_mobile::settle_mobile_outcome(self.app.clone(), &gateway, &attempt, outcome);
            }
            if !chan_mobile::signin_attempt_is_current(&gateway, &attempt) {
                self.finish_signin(id);
            }
        }
    }
}

impl MobilePlatform for AndroidPlatform {
    fn client_label_prefix(&self) -> &'static str {
        crate::PAT_LABEL_PREFIX
    }
    fn build_id(&self) -> &'static str {
        crate::BUILD_ID
    }

    fn install_webview_proxy(&self, addr: SocketAddr) -> Result<(), String> {
        self.native.with_env(|env| {
            let host = env
                .new_string(addr.ip().to_string())
                .map_err(|_| "Cannot encode proxy address")?;
            self.native.bridge(
                env,
                "installProxy",
                "(Ljava/lang/String;I)V",
                &[(&host).into(), JValue::Int(i32::from(addr.port()))],
            )?;
            tracing::info!("Android WebView proxy confirmed");
            Ok(())
        })
    }

    fn install_cookies(
        &self,
        origin: &str,
        gate: &str,
        csrf: &str,
        access: Option<AccessGuard>,
    ) -> Result<(), String> {
        if let Some(access) = &access {
            access.check(origin)?;
        }
        let writer = match &access {
            Some(access) => access.cookie_writer(origin)?,
            None => chan_mobile::cookie_writer_for_origin(&self.app, origin)?,
        };
        let id = self.native.id();
        let (request, recv) = self.cookies.begin(id, origin.into(), access, writer)?;
        let native = Arc::clone(&self.native);
        let (origin, gate, csrf) = (origin.to_string(), gate.to_string(), csrf.to_string());
        let posted = self.native.post(move |env| {
            let platform = PLATFORM.get().expect("UI dispatch follows platform setup");
            let result = (|| {
                let origin = env
                    .new_string(origin)
                    .map_err(|_| "Cannot encode cookie origin")?;
                let gate = env
                    .new_string(gate)
                    .map_err(|_| "Cannot encode session cookie")?;
                let csrf = env
                    .new_string(csrf)
                    .map_err(|_| "Cannot encode session cookie")?;
                native.bridge(
                    env,
                    "installCookies",
                    "(JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                    &[
                        JValue::Long(id),
                        (&origin).into(),
                        (&gate).into(),
                        (&csrf).into(),
                    ],
                )?;
                Ok(())
            })();
            if let Err(error) = result {
                platform.cookies.finish(id, Err(error));
            }
        });
        if let Err(error) = posted {
            self.cookies.finish(id, Err(error.clone()));
            return Err(error);
        }
        request.wait(recv, NATIVE_WAIT)
    }

    fn stop_webview_loading(&self, window_label: &str) -> Result<(), String> {
        if window_label != "main" {
            return Err("Unknown Android WebView".into());
        }
        self.native.on_ui(|native, env, call| {
            call.check()?;
            native.bridge(env, "stopLoading", "()V", &[]).map(|_| ())
        })
    }

    fn start_signin(
        &self,
        authorize_url: &str,
        gateway_id: &str,
        attempt: Arc<GatewayAttempt>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let id = self.native.id();
        let gateway = gateway_id.to_string();
        let url = authorize_url.to_string();
        let result = self.native.on_ui(move |native, env, call| {
            if !chan_mobile::signin_attempt_is_current(&gateway, &attempt) {
                return Err("Sign-in attempt was superseded".into());
            }
            // Admission and launch share the Java UI queue. A delayed caller
            // must not overwrite the native holder for a newer browser launch.
            let platform = PLATFORM.get().expect("sign-in follows platform setup");
            let mut slot = platform
                .signin
                .lock()
                .map_err(|_| "Android sign-in state is unavailable")?;
            call.check()?;
            *slot = Some(SignIn {
                id,
                gateway,
                attempt,
            });
            drop(slot);
            let url = env
                .new_string(url)
                .map_err(|_| "Cannot encode sign-in URL")?;
            call.check()?;
            match native.bridge(
                env,
                "launchSignIn",
                "(JLjava/lang/String;)Ljava/lang/String;",
                &[JValue::Long(id), (&url).into()],
            )? {
                Some(error) => Err(error),
                None => Ok(()),
            }
        });
        if result.is_err() {
            self.finish_signin(id);
        } else {
            tauri::async_runtime::spawn(async move {
                if !*shutdown.borrow_and_update() {
                    let _ = shutdown.changed().await;
                }
                if let Some(platform) = PLATFORM.get() {
                    platform.finish_signin(id);
                }
            });
        }
        result
    }

    fn load_pat(&self, account: &str) -> Result<Option<StoredPat>, String> {
        let Some(value) = self.native.credential("load", account.into(), None)? else {
            return Ok(None);
        };
        match serde_json::from_str(&value) {
            Ok(pat) => Ok(Some(pat)),
            Err(_) => {
                self.clear_pat(account)?;
                Ok(None)
            }
        }
    }

    fn store_pat(&self, account: &str, pat: &StoredPat) -> Result<(), String> {
        let value = serde_json::to_string(pat).map_err(|_| "Cannot encode gateway credential")?;
        self.native
            .credential("store", account.into(), Some(value))
            .map(|_| ())
    }

    fn clear_pat(&self, account: &str) -> Result<(), String> {
        self.native
            .credential("clear", account.into(), None)
            .map(|_| ())
    }

    fn on_main_webview_ready(&self) {
        let native = Arc::clone(&self.native);
        let _ = self.native.post(move |env| {
            let _ = native.bridge(env, "mainWebViewReady", "()V", &[]);
        });
    }

    fn open_tunnel_view(&self, url: &str) -> Result<(), String> {
        let url = url.to_string();
        self.native.on_ui(move |native, env, call| {
            call.check()?;
            let url = env
                .new_string(url)
                .map_err(|_| "Cannot encode the tunnel's address")?;
            match native.bridge(
                env,
                "openTunnelView",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[(&url).into()],
            )? {
                Some(error) => Err(error),
                None => Ok(()),
            }
        })
    }

    fn install_lifecycle_observer(&self) -> Result<(), String> {
        let native = Arc::clone(&self.native);
        // First WebView creation can occupy the Java looper. Setup must not wait on it.
        self.native.post(move |env| {
            if native.bridge(env, "enableNative", "()V", &[]).is_err() {
                tracing::error!("Android lifecycle observer installation failed");
            }
        })
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeRunUi(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
) {
    if let Some(platform) = PLATFORM.get() {
        platform.native.run_ui(&mut env, id);
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeResume(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    serial: jlong,
) {
    let Some(platform) = PLATFORM.get() else {
        return;
    };
    // Capture before spawning: a later stop must supersede this generation.
    let ticket = chan_mobile::foreground_resume_ticket(&platform.app);
    tauri::async_runtime::spawn(async move {
        let completed = match ticket {
            Ok(ticket) => crate::lifecycle::resume_completed(
                chan_mobile::complete_mobile_foreground_resume(&platform.app, ticket).await,
            ),
            Err(_) => false,
        };
        let native = Arc::clone(&platform.native);
        let _ = platform.native.post(move |env| {
            let _ = native.bridge(
                env,
                "completeForegroundResume",
                "(JZ)V",
                &[
                    JValue::Long(serial),
                    JValue::Bool(if completed { JNI_TRUE } else { JNI_FALSE }),
                ],
            );
        });
    });
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeSuspend(
    _: JNIEnv<'_>,
    _: JClass<'_>,
) {
    if let Some(platform) = PLATFORM.get() {
        if chan_mobile::suspend_mobile(&platform.app).is_err() {
            tracing::warn!("Android background suspension failed");
        }
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeAuthCallback(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
    raw: JString<'_>,
) {
    if let Some(platform) = PLATFORM.get() {
        match crate::native::string(&mut env, raw.into()) {
            Ok(Some(raw)) => platform.settle(id, MobileAuthOutcome::CallbackUrl(raw)),
            _ => platform.settle(
                id,
                MobileAuthOutcome::Failed("Cannot read browser callback".into()),
            ),
        }
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeAuthDismissed(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
) {
    if let Some(platform) = PLATFORM.get() {
        platform.settle(id, MobileAuthOutcome::Cancelled);
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeCookieRequestCurrent(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
) -> jboolean {
    let Some(platform) = PLATFORM.get() else {
        return JNI_FALSE;
    };
    if platform.cookies.current(id) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeCookiesComplete(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
    error: JString<'_>,
) {
    if let Some(platform) = PLATFORM.get() {
        platform.cookies.finish(
            id,
            if error.is_null() {
                Ok(())
            } else {
                Err("Android session cookie installation failed".into())
            },
        );
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeBack(
    _: JNIEnv<'_>,
    _: JClass<'_>,
) -> jboolean {
    let Some(platform) = PLATFORM.get() else {
        return JNI_FALSE;
    };
    match chan_mobile::main_is_launcher(&platform.app) {
        Ok(true) => {
            tracing::info!("Android nativeBack: background launcher");
            JNI_TRUE
        }
        Ok(false) => {
            tracing::info!("Android nativeBack: navigate to launcher");
            chan_mobile::back_to_computers(&platform.app);
            JNI_FALSE
        }
        Err(_) => {
            tracing::warn!("Android Back has no committed main page");
            JNI_FALSE
        }
    }
}
