//! iOS authentication session and lifecycle adapter.

use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock};

use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{
    class, define_class, extern_methods, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker,
};
use objc2_foundation::{NSError, NSNotification, NSNotificationCenter, NSString, NSURL};
use tokio::sync::watch;

use chan_mobile::GatewayAttempt;

use chan_mobile::{MobileAuthOutcome, MOBILE_CALLBACK_SCHEME};

#[link(name = "AuthenticationServices", kind = "framework")]
extern "C" {}

/// Start the sign-in sheet for the pending slot's authorize URL, on the
/// main thread. The session completion forwards into the exact desktop
/// settle; a slot shutdown (expiry, re-click, cancel) cancels the sheet.
/// A start failure fails the live slot directly, since no completion will
/// ever fire for it; the caller clears the rest on `Err`.
pub(crate) fn start_mobile_signin<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    authorize_url: &str,
    gateway_id: &str,
    attempt: &Arc<GatewayAttempt>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
    {
        let app = app.clone();
        let gateway_id = gateway_id.to_string();
        let attempt = Arc::clone(attempt);
        tauri::async_runtime::spawn(async move {
            let outcome = outcome_rx.await.unwrap_or(MobileAuthOutcome::Failed(
                "the sign-in sheet closed without an answer".to_string(),
            ));
            // Release on the main thread: the drop may deallocate the
            // session. Independent of the settle below either way.
            let release = {
                let gateway_id = gateway_id.clone();
                let attempt = Arc::clone(&attempt);
                move || release_mobile_session_for(&gateway_id, &attempt)
            };
            let _ = app.run_on_main_thread(release);
            chan_mobile::settle_mobile_outcome(app, &gateway_id, &attempt, outcome);
        });
    }
    {
        let app = app.clone();
        let gateway_id = gateway_id.to_string();
        let attempt = Arc::clone(attempt);
        tauri::async_runtime::spawn(async move {
            let mut shutdown = shutdown;
            let _ = shutdown.changed().await;
            let _ = app.run_on_main_thread(move || {
                cancel_mobile_session_for(&gateway_id, &attempt);
            });
        });
    }
    let start = {
        let gateway_id = gateway_id.to_string();
        let attempt = Arc::clone(attempt);
        let authorize_url = authorize_url.to_string();
        move || {
            let outcome_tx = Arc::new(Mutex::new(Some(outcome_tx)));
            if let Err(error) = start_mobile_session(
                &authorize_url,
                &gateway_id,
                &attempt,
                Arc::clone(&outcome_tx),
            ) {
                if let Some(tx) = outcome_tx.lock().unwrap().take() {
                    let _ = tx.send(MobileAuthOutcome::Failed(error));
                }
            }
        }
    };
    app.run_on_main_thread(start)
        .map_err(|e| format!("starting the sign-in sheet: {e}"))?;
    Ok(())
}

/// The presented session object. Neither `AnyObject` nor a plain
/// pointer to it carries `Send`, so the pointer rides a wrapper whose
/// `Send` holds by main-thread confinement: every store, message, and
/// reclaim runs on the main thread.
struct MainSession(NonNull<AnyObject>);

// SAFETY: main-thread confinement, as above; the holder is touched from
// the main thread at the start and from main-dispatched closures for
// cancel and release.
unsafe impl Send for MainSession {}

/// A presented session plus its provider (the provider property is weak,
/// so both are retained here) and the attempt they belong to, so a stale
/// shutdown or completion can never cancel or release a successor's. The
/// holder owns the session's +1 from init, and cancel plus release
/// reclaim exactly once.
struct MobileSession {
    session: MainSession,
    _provider: Retained<MobileAuthPresentationProvider>,
    gateway_id: String,
    attempt: Arc<GatewayAttempt>,
}

static MOBILE_SESSION: Mutex<Option<MobileSession>> = Mutex::new(None);

fn mobile_session_matches(
    presented: &MobileSession,
    gateway_id: &str,
    attempt: &Arc<GatewayAttempt>,
) -> bool {
    presented.gateway_id == gateway_id && Arc::ptr_eq(&presented.attempt, attempt)
}

/// Cancel this attempt's sheet, if it still owns the holder. Main thread
/// only, like the start.
fn cancel_mobile_session_for(gateway_id: &str, attempt: &Arc<GatewayAttempt>) {
    let mut holder = MOBILE_SESSION.lock().unwrap();
    if holder
        .as_ref()
        .is_some_and(|presented| mobile_session_matches(presented, gateway_id, attempt))
    {
        if let Some(presented) = holder.take() {
            // SAFETY: the holder owns this +1 and the object is alive
            // here; the reclaim below releases exactly once.
            unsafe {
                let session = &*presented.session.0.as_ptr();
                let _: () = msg_send![session, cancel];
                drop(Retained::from_raw(presented.session.0.as_ptr()));
            }
        }
    }
}

/// Release this attempt's sheet after its completion fired, if it still
/// owns the holder. A successor's presentation survives its
/// predecessor's late answer. Main thread only: the drop may deallocate.
fn release_mobile_session_for(gateway_id: &str, attempt: &Arc<GatewayAttempt>) {
    let mut holder = MOBILE_SESSION.lock().unwrap();
    if holder
        .as_ref()
        .is_some_and(|presented| mobile_session_matches(presented, gateway_id, attempt))
    {
        if let Some(presented) = holder.take() {
            // SAFETY: same ownership as the cancel path; the drop
            // releases the +1 init handed over.
            drop(unsafe { Retained::from_raw(presented.session.0.as_ptr()) });
        }
    }
}

/// Build and start the session. Main thread only; the completion crosses
/// to the forwarder task through the outcome sender.
fn start_mobile_session(
    authorize_url: &str,
    gateway_id: &str,
    attempt: &Arc<GatewayAttempt>,
    outcome_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<MobileAuthOutcome>>>>,
) -> Result<(), String> {
    if MainThreadMarker::new().is_none() {
        return Err("the sign-in sheet starts on the main thread only".to_string());
    }
    let url = NSURL::URLWithString(&NSString::from_str(authorize_url))
        .ok_or_else(|| "building the authorize URL".to_string())?;
    let scheme = NSString::from_str(MOBILE_CALLBACK_SCHEME);
    // The completion answers exactly once with a callback URL or an
    // error; every capture is Send, and the outcome crosses to the
    // forwarder task. The block never panics: a panic here would unwind
    // through ObjC.
    let completion = RcBlock::new(move |callback_url: *mut NSURL, error: *mut NSError| {
        let outcome = read_session_outcome(callback_url, error);
        if let Some(tx) = outcome_tx.lock().unwrap().take() {
            let _ = tx.send(outcome);
        }
    });
    let provider = MobileAuthPresentationProvider::new();
    // SAFETY: the session's designated initializer; the session copies
    // (retains) the block, and the holder retains the session plus the
    // provider until the completion or a shutdown cancel releases them.
    let allocated: Allocated<AnyObject> =
        unsafe { msg_send![class!(ASWebAuthenticationSession), alloc] };
    if Allocated::as_ptr(&allocated).is_null() {
        return Err("allocating the sign-in sheet".to_string());
    }
    let session: Retained<AnyObject> = unsafe {
        msg_send![allocated, initWithURL: &*url, callbackURLScheme: &*scheme, completionHandler: &*completion]
    };
    unsafe {
        let _: () = msg_send![&session, setPresentationContextProvider: &*provider];
    }
    let started: bool = unsafe { msg_send![&session, start] };
    if !started {
        return Err("the sign-in sheet refused to start".to_string());
    }
    MOBILE_SESSION.lock().unwrap().replace(MobileSession {
        // The +1 from init transfers into the holder; cancel and release
        // reclaim it exactly once. Non-null by construction from a live
        // object.
        session: MainSession(NonNull::new(Retained::into_raw(session)).expect("a live session")),
        _provider: provider,
        gateway_id: gateway_id.to_string(),
        attempt: Arc::clone(attempt),
    });
    Ok(())
}

/// Read the session completion into an outcome. The objects are alive for
/// the call, which is the only time they are touched.
fn read_session_outcome(callback_url: *mut NSURL, error: *mut NSError) -> MobileAuthOutcome {
    if !callback_url.is_null() {
        let url = unsafe { &*callback_url };
        match url.absoluteString() {
            Some(answer) => return MobileAuthOutcome::CallbackUrl(answer.to_string()),
            None => {
                return MobileAuthOutcome::Failed(
                    "the sign-in sheet answered without a URL".to_string(),
                );
            }
        }
    }
    if error.is_null() {
        return MobileAuthOutcome::Failed("the sign-in sheet answered nothing".to_string());
    }
    let error = unsafe { &*error };
    let domain = error.domain().to_string();
    // ASWebAuthenticationSessionErrorCodeCanceledLogin: the user dismissed
    // the sheet. Every other error fails the slot with the system's words.
    if domain == "com.apple.AuthenticationServices.WebAuthenticationSession" && error.code() == 1 {
        return MobileAuthOutcome::Cancelled;
    }
    MobileAuthOutcome::Failed(format!(
        "sign-in failed in the browser: {} ({domain} {})",
        error.localizedDescription(),
        error.code(),
    ))
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and the provider
    // holds no ivars and implements no Drop.
    #[unsafe(super(NSObject))]
    struct MobileAuthPresentationProvider;

    unsafe impl NSObjectProtocol for MobileAuthPresentationProvider {}

    impl MobileAuthPresentationProvider {
        /// The window the sheet presents from: the key window of the
        /// foreground-active window scene, else its first window. Null
        /// when no scene answers, and the session then fails through
        /// the completion instead of presenting nowhere.
        #[unsafe(method(presentationAnchorForWebAuthenticationSession:))]
        fn presentation_anchor(&self, _session: *mut AnyObject) -> *mut AnyObject {
            // Scene lookup: the app is scene-based, where the legacy
            // shared-application windows answer nil. All public API.
            let app: *mut AnyObject =
                unsafe { msg_send![class!(UIApplication), sharedApplication] };
            if app.is_null() {
                return std::ptr::null_mut();
            }
            // SAFETY: the application is non-null per the check above and
            // alive for the process; every object below is autoreleased
            // and used immediately on this main-thread call.
            unsafe {
                let app = &*app;
                let scenes: *mut AnyObject = msg_send![app, connectedScenes];
                if scenes.is_null() {
                    return std::ptr::null_mut();
                }
                let scenes: *mut AnyObject = msg_send![&*scenes, allObjects];
                if scenes.is_null() {
                    return std::ptr::null_mut();
                }
                let scenes = &*scenes;
                let count: usize = msg_send![scenes, count];
                for index in 0..count {
                    let scene: *mut AnyObject = msg_send![scenes, objectAtIndex: index];
                    if scene.is_null() {
                        continue;
                    }
                    let scene = &*scene;
                    // Foreground-active scenes only (0); the rest cannot
                    // present.
                    let state: isize = msg_send![scene, activationState];
                    if state != 0 {
                        continue;
                    }
                    // A scene of any other kind has no windows; ask
                    // instead of assuming the class.
                    let has_windows: bool =
                        msg_send![scene, respondsToSelector: sel!(windows)];
                    if !has_windows {
                        continue;
                    }
                    let windows: *mut AnyObject = msg_send![scene, windows];
                    if windows.is_null() {
                        continue;
                    }
                    let windows = &*windows;
                    let windows_count: usize = msg_send![windows, count];
                    let mut first: *mut AnyObject = std::ptr::null_mut();
                    for window_index in 0..windows_count {
                        let window: *mut AnyObject =
                            msg_send![windows, objectAtIndex: window_index];
                        if window.is_null() {
                            continue;
                        }
                        if first.is_null() {
                            first = window;
                        }
                        let is_key: bool = msg_send![&*window, isKeyWindow];
                        if is_key {
                            return window;
                        }
                    }
                    if !first.is_null() {
                        return first;
                    }
                }
                std::ptr::null_mut()
            }
        }
    }
);

impl MobileAuthPresentationProvider {
    extern_methods!(
        // SAFETY: `new` allocates and runs NSObject's designated
        // initializer; the provider holds no ivars.
        #[unsafe(method(new))]
        fn new() -> Retained<Self>;
    );
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and the observer
    // holds no Drop ivars; the handles drop with it, on no fixed thread,
    // which both tolerate.
    #[unsafe(super(NSObject))]
    #[ivars = (tauri::AppHandle,)]
    struct MobileLifecycleObserver;

    unsafe impl NSObjectProtocol for MobileLifecycleObserver {}

    impl MobileLifecycleObserver {
        #[unsafe(method(mobileAppDidEnterBackground:))]
        fn did_enter_background(&self, _notification: &NSNotification) {
            if let Err(error) = chan_mobile::suspend_mobile(&self.ivars().0) {
                tracing::warn!(%error, "suspending mobile state failed");
            }
        }

        #[unsafe(method(mobileAppWillEnterForeground:))]
        fn will_enter_foreground(&self, _notification: &NSNotification) {
            let app = self.ivars().0.clone();
            let ticket = match chan_mobile::foreground_resume_ticket(&app) {
                Ok(ticket) => ticket,
                Err(error) => {
                    tracing::warn!(%error, "capturing foreground resume failed");
                    return;
                }
            };
            tauri::async_runtime::spawn(async move {
                let _ = chan_mobile::complete_mobile_foreground_resume(&app, ticket).await;
            });
        }
    }
);

impl MobileLifecycleObserver {
    fn new(app: tauri::AppHandle) -> Retained<Self> {
        let this = Self::alloc().set_ivars((app,));
        // SAFETY: NSObject's designated initializer, sent once to a
        // freshly allocated object whose ivars are set.
        unsafe { msg_send![super(this), init] }
    }
}

static MOBILE_LIFECYCLE_REGISTER: Mutex<()> = Mutex::new(());
static MOBILE_LIFECYCLE: OnceLock<Retained<MobileLifecycleObserver>> = OnceLock::new();

/// Observe background and foreground transitions once per process,
/// registered by the iOS adapter during shared boot. Any thread may register;
/// the callbacks only flip the poll flag and spawn resync ticks.
pub(crate) fn ensure_mobile_lifecycle_observer(app: &tauri::AppHandle) {
    let _register = MOBILE_LIFECYCLE_REGISTER.lock().unwrap();
    if MOBILE_LIFECYCLE.get().is_some() {
        return;
    }
    let observer = MobileLifecycleObserver::new(app.clone());
    let center = NSNotificationCenter::defaultCenter();
    // The notification names as strings: the center matches names, so no
    // UIKit constants are needed to observe them.
    let background = NSString::from_str("UIApplicationDidEnterBackgroundNotification");
    let foreground = NSString::from_str("UIApplicationWillEnterForegroundNotification");
    // SAFETY: the observer answers both selectors, each taking the one
    // notification the center passes, and MOBILE_LIFECYCLE retains it for
    // the app's life, so no center messages a freed object.
    unsafe {
        center.addObserver_selector_name_object(
            &observer,
            sel!(mobileAppDidEnterBackground:),
            Some(&background),
            None,
        );
        center.addObserver_selector_name_object(
            &observer,
            sel!(mobileAppWillEnterForeground:),
            Some(&foreground),
            None,
        );
    }
    let _ = MOBILE_LIFECYCLE.set(observer);
}
