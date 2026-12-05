//! iOS share sheet for a file the main WebView downloaded:
//! `UIActivityViewController` over the app's WebView, whose Save to Files
//! keeps the file where the user picks. It is presented from the top of
//! whatever the WebView's controller already shows (an earlier sheet, the
//! tunnel view), since UIKit ignores a presentation from a controller that
//! is presenting. On an iPad the sheet is a popover, which UIKit refuses to
//! present without an anchor: it is anchored at the presenter's center with
//! no arrow. Save Image is left out: it needs a Photos usage description
//! the app does not declare.

use std::path::Path;

use objc2::rc::{Allocated, Retained};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSString, NSURL};
use tauri::Manager;

#[link(name = "UIKit", kind = "framework")]
extern "C" {
    static UIActivityTypeSaveToCameraRoll: &'static NSString;
}

/// Present the share sheet on `path` over the controller that hosts the
/// app's WebView.
pub(crate) fn open(app: &tauri::AppHandle, path: &Path) -> Result<(), String> {
    let path = path
        .to_str()
        .ok_or_else(|| "a downloaded file's path is not UTF-8".to_string())?
        .to_owned();
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "the app's WebView is unavailable".to_string())?;
    window
        .with_webview(move |webview| {
            // SAFETY: Tauri runs this on the UI thread with the live view
            // controller that hosts the WKWebView; the controllers it
            // presents are UIKit's, read on the UI thread without being kept.
            // The sheet is built by its designated initializer and retained
            // by the presentation; the popover controller and the view are
            // UIKit's own. UIKit's activity type constant is a static string.
            unsafe {
                let file = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path), false);
                let items = NSArray::from_retained_slice(&[file]);
                let mut host = &*webview.view_controller().cast::<AnyObject>();
                loop {
                    let presented: *mut AnyObject = msg_send![host, presentedViewController];
                    match presented.as_ref() {
                        Some(next) => host = next,
                        None => break,
                    }
                }
                let allocated: Allocated<AnyObject> =
                    msg_send![class!(UIActivityViewController), alloc];
                let no_activities: Option<&AnyObject> = None;
                let sheet: Retained<AnyObject> = msg_send![
                    allocated,
                    initWithActivityItems: &*items,
                    applicationActivities: no_activities
                ];
                let excluded = NSArray::from_slice(&[UIActivityTypeSaveToCameraRoll]);
                let _: () = msg_send![&*sheet, setExcludedActivityTypes: &*excluded];
                let popover: Option<Retained<AnyObject>> =
                    msg_send![&*sheet, popoverPresentationController];
                let view: Option<Retained<AnyObject>> = msg_send![host, view];
                if let (Some(popover), Some(view)) = (popover, view) {
                    let bounds: CGRect = msg_send![&*view, bounds];
                    let center = CGPoint::new(
                        bounds.origin.x + bounds.size.width / 2.0,
                        bounds.origin.y + bounds.size.height / 2.0,
                    );
                    let anchor = CGRect::new(center, CGSize::new(0.0, 0.0));
                    let _: () = msg_send![&*popover, setSourceView: &*view];
                    let _: () = msg_send![&*popover, setSourceRect: anchor];
                    let _: () = msg_send![&*popover, setPermittedArrowDirections: 0usize];
                }
                let none: Option<&block2::Block<dyn Fn()>> = None;
                let _: () = msg_send![
                    host,
                    presentViewController: &*sheet,
                    animated: true,
                    completion: none
                ];
            }
        })
        .map_err(|error| format!("offering the downloaded file: {error}"))
}
