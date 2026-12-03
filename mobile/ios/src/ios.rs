//! iOS entry and native back gesture for the shared mobile runtime.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use tauri::Manager;

use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, NSObjectProtocol, Sel};
use objc2::{class, define_class, extern_methods, msg_send, sel};

/// The app handle for the back gesture: set once in setup, read when
/// the swipe ends for the life of the process.
static BACK_APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Whether the back gesture installed on `"main"`'s `UIWindow`. Checked and
/// set inside the `with_webview` main-thread closure so a windowless early
/// call cannot mark installation done prematurely.
static BACK_GESTURE_DONE: AtomicBool = AtomicBool::new(false);

/// Address of the `UIWindow` that already carries our recognizer, preventing
/// duplicate attachment if setup and page load enqueue concurrent closures.
static ATTACHED_UI_WINDOW: AtomicUsize = AtomicUsize::new(0);

static BACK_GESTURE_TARGET: OnceLock<Retained<BackGestureTarget>> = OnceLock::new();
static BACK_GESTURE_DELEGATE: OnceLock<Retained<BackGestureDelegate>> = OnceLock::new();

/// Run the iOS app with this crate's Tauri context and native adapter.
pub fn run() {
    chan_mobile::run(tauri::generate_context!(), |app| {
        Arc::new(crate::platform::IosPlatform::new(app))
    });
}

#[tauri::mobile_entry_point]
pub fn ios_entry() {
    run();
}

pub(crate) fn stash_back_app(app: &tauri::AppHandle) {
    let _ = BACK_APP.set(app.clone());
}

/// Drop the prev/next/Done bar iOS stacks on the software keyboard. The
/// terminal's own key bar carries a hide-keyboard key, so the system bar only
/// costs vertical space. WebKit has no public switch for it: the bar is the
/// `inputAccessoryView` of the private `WKContentView`, the view that takes
/// first responder when web content gains focus, so replace that getter with
/// one returning nil. The patch is per class, so every web input in the
/// process loses the bar. If a future WebKit renames the class, the lookup
/// fails and the bar returns; nothing else changes.
pub(crate) fn hide_keyboard_accessory_bar() {
    type Getter = extern "C-unwind" fn(*mut AnyObject, Sel) -> *mut AnyObject;
    extern "C-unwind" fn no_accessory_view(_this: *mut AnyObject, _cmd: Sel) -> *mut AnyObject {
        std::ptr::null_mut()
    }
    let Some(class) = AnyClass::get(c"WKContentView") else {
        tracing::warn!("WKContentView not found; iOS keyboard accessory bar stays");
        return;
    };
    // SAFETY: `no_accessory_view` has the `@@:` signature of the getter it
    // replaces (returns id, takes self and _cmd), so calls through the
    // untyped `Imp` reach it with matching arguments, and nil is UIKit's "no
    // accessory view". `class_replaceMethod` is thread-safe and the class
    // lives for the process.
    unsafe {
        let imp: Imp = std::mem::transmute::<Getter, Imp>(no_accessory_view);
        objc2::ffi::class_replaceMethod(
            (class as *const AnyClass).cast_mut(),
            sel!(inputAccessoryView),
            imp,
            c"@@:".as_ptr(),
        );
    }
    tracing::info!("iOS keyboard accessory bar hidden");
}

/// Install the native back affordance on `"main"`'s `UIWindow` if it is not
/// yet in place. Dispatches onto `"main"`'s `WKWebView` so `BACK_GESTURE_DONE`
/// flips only after a non-null `UIWindow` receives the recognizer.
pub(crate) fn ensure_back_gesture() {
    if BACK_GESTURE_DONE.load(Ordering::SeqCst) {
        return;
    }
    let Some(app) = BACK_APP.get() else {
        tracing::warn!("iOS back gesture checked before app handle was stored");
        return;
    };
    let Some(main) = app.get_webview_window("main") else {
        tracing::warn!("iOS back gesture found no main webview window");
        return;
    };
    if let Err(error) = main.with_webview(|wv| {
        install_back_gesture_on_webview(wv.inner());
    }) {
        tracing::warn!(%error, "scheduling iOS back gesture on main webview failed");
    }
}

/// Navigate the single webview home unless it already shows the launcher.
fn back_to_computers(app: &tauri::AppHandle) {
    chan_mobile::back_to_computers(app);
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the target holds
    // no ivars and implements no Drop.
    #[unsafe(super(NSObject))]
    struct BackGestureTarget;

    unsafe impl NSObjectProtocol for BackGestureTarget {}

    impl BackGestureTarget {
        /// Left-edge swipe ended: navigate home. The recognizer fires on
        /// the main thread; the sender is never null for action messages.
        #[unsafe(method(handleSwipe:))]
        fn handle_swipe(&self, recognizer: *mut AnyObject) {
            if recognizer.is_null() {
                return;
            }
            // UIGestureRecognizerStateEnded == 3, stable API contract.
            // AnyObject keeps UIKit out of the dependency list.
            let state: isize = unsafe { msg_send![&*recognizer, state] };
            if state != 3 {
                return;
            }
            let Some(app) = BACK_APP.get() else {
                tracing::warn!("back gesture with no app handle yet");
                return;
            };
            back_to_computers(app);
        }
    }
);

impl BackGestureTarget {
    extern_methods!(
        // SAFETY: `new` allocates and runs NSObject's designated
        // initializer; the target holds no ivars.
        #[unsafe(method(new))]
        fn new() -> Retained<Self>;
    );
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the delegate holds
    // no ivars and implements no Drop.
    #[unsafe(super(NSObject))]
    struct BackGestureDelegate;

    unsafe impl NSObjectProtocol for BackGestureDelegate {}

    impl BackGestureDelegate {
        /// Allow the left-edge recognizer to arbitrate simultaneously with
        /// WKWebView's internal pan and scroll recognizers.
        #[unsafe(method(gestureRecognizer:shouldRecognizeSimultaneouslyWithGestureRecognizer:))]
        fn should_recognize_simultaneously(
            &self,
            gesture_recognizer: *mut AnyObject,
            other_gesture_recognizer: *mut AnyObject,
        ) -> bool {
            !gesture_recognizer.is_null() && !other_gesture_recognizer.is_null()
        }
    }
);

impl BackGestureDelegate {
    extern_methods!(
        // SAFETY: `new` allocates and runs NSObject's designated
        // initializer; the delegate holds no ivars.
        #[unsafe(method(new))]
        fn new() -> Retained<Self>;
    );
}

/// Attach the left-edge swipe recognizer to `"main"`'s owning `UIWindow`.
/// Must run on the main thread inside `with_webview` so `[wk_webview window]`
/// is valid and `BACK_GESTURE_DONE` reflects real attachment.
fn install_back_gesture_on_webview(wk_webview_ptr: *mut std::ffi::c_void) {
    if BACK_GESTURE_DONE.load(Ordering::SeqCst) {
        return;
    }
    if wk_webview_ptr.is_null() {
        tracing::warn!("iOS back gesture received a null WKWebView pointer");
        return;
    }
    // SAFETY: `with_webview` runs on the main thread with a live WKWebView;
    // every UIKit object is null-checked before use, and target/delegate live
    // in OnceLock for the process lifetime.
    unsafe {
        let wk_webview = &*wk_webview_ptr.cast::<AnyObject>();
        let ui_window: *mut AnyObject = msg_send![wk_webview, window];
        if ui_window.is_null() {
            tracing::debug!("iOS back gesture deferred until main WKWebView has a UIWindow");
            return;
        }
        let window_addr = ui_window as usize;
        if ATTACHED_UI_WINDOW.load(Ordering::SeqCst) == window_addr {
            BACK_GESTURE_DONE.store(true, Ordering::SeqCst);
            return;
        }
        let target = BACK_GESTURE_TARGET.get_or_init(BackGestureTarget::new);
        let delegate = BACK_GESTURE_DELEGATE.get_or_init(BackGestureDelegate::new);
        let allocated: Allocated<AnyObject> =
            msg_send![class!(UIScreenEdgePanGestureRecognizer), alloc];
        if Allocated::as_ptr(&allocated).is_null() {
            tracing::warn!("allocating UIScreenEdgePanGestureRecognizer returned nil");
            return;
        }
        let swipe: Option<Retained<AnyObject>> = msg_send![
            allocated,
            initWithTarget: &**target,
            action: sel!(handleSwipe:)
        ];
        let Some(swipe) = swipe else {
            tracing::warn!("initializing UIScreenEdgePanGestureRecognizer returned nil");
            return;
        };
        // UIRectEdgeLeft == 1 << 1, stable API contract.
        let _: () = msg_send![&*swipe, setEdges: 2usize];
        let _: () = msg_send![&*swipe, setDelegate: &**delegate];
        let _: () = msg_send![&*ui_window, addGestureRecognizer: &*swipe];
        ATTACHED_UI_WINDOW.store(window_addr, Ordering::SeqCst);
        BACK_GESTURE_DONE.store(true, Ordering::SeqCst);
        tracing::info!("iOS back gesture installed on main UIWindow");
    }
}
