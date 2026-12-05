//! iOS view of a `cs tunnel` listener: Apple's in-app Safari view,
//! `SFSafariViewController`, presented over the app's WebView. It keeps the
//! app in the foreground, so the tunnel stays open while it shows; it has no
//! access to the app's IPC; and it keeps its cookies and storage apart from
//! the app's WebView. Its own Done closes it.

use objc2::rc::{Allocated, Retained};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::{NSString, NSURL};
use tauri::Manager;

#[link(name = "SafariServices", kind = "framework")]
extern "C" {}

/// Present the Safari view on `url` over the controller that hosts the app's
/// WebView.
pub(crate) fn open(app: &tauri::AppHandle, url: &str) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "the app's WebView is unavailable".to_string())?;
    let url = url.to_string();
    window
        .with_webview(move |webview| {
            let Some(url) = NSURL::URLWithString(&NSString::from_str(&url)) else {
                tracing::warn!("a tunnel's address is not a URL");
                return;
            };
            // SAFETY: Tauri runs this on the UI thread with the live view
            // controller that hosts the WKWebView. The Safari view is built by
            // its designated initializer and retained by the presentation.
            unsafe {
                let host = &*webview.view_controller().cast::<AnyObject>();
                let allocated: Allocated<AnyObject> =
                    msg_send![class!(SFSafariViewController), alloc];
                let safari: Retained<AnyObject> = msg_send![allocated, initWithURL: &*url];
                let none: Option<&block2::Block<dyn Fn()>> = None;
                let _: () = msg_send![
                    host,
                    presentViewController: &*safari,
                    animated: true,
                    completion: none
                ];
            }
        })
        .map_err(|error| format!("opening the tunnel view: {error}"))
}
