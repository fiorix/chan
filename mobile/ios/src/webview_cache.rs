//! iOS half of the one-time WebView cache clean-up (`chan_mobile`'s
//! `webview_cache`): WebKit's default data store, the one the app's
//! WKWebView uses, drops its disk, memory and fetch caches and its service
//! workers. Local storage and cookies stay.

use std::cell::Cell;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::{NSDate, NSSet, NSString};

#[link(name = "WebKit", kind = "framework")]
extern "C" {
    static WKWebsiteDataTypeDiskCache: &'static NSString;
    static WKWebsiteDataTypeMemoryCache: &'static NSString;
    static WKWebsiteDataTypeFetchCache: &'static NSString;
    static WKWebsiteDataTypeServiceWorkerRegistrations: &'static NSString;
}

/// Start the clear on the main thread, where boot's setup runs; WebKit
/// calls the completion there, and `done` with it.
pub(crate) fn clear(done: Box<dyn FnOnce(Result<(), String>) + Send>) {
    if objc2_foundation::MainThreadMarker::new().is_none() {
        done(Err(
            "the WebView cache clears on the main thread only".to_string()
        ));
        return;
    }
    let done = Cell::new(Some(done));
    let completion = RcBlock::new(move || {
        if let Some(done) = done.take() {
            done(Ok(()));
        }
    });
    // SAFETY: the type names are WebKit's own constants, the store is the
    // process default, and WebKit copies the completion block.
    unsafe {
        let types = NSSet::from_slice(&[
            WKWebsiteDataTypeDiskCache,
            WKWebsiteDataTypeMemoryCache,
            WKWebsiteDataTypeFetchCache,
            WKWebsiteDataTypeServiceWorkerRegistrations,
        ]);
        let since = NSDate::distantPast();
        let store: Retained<AnyObject> = msg_send![class!(WKWebsiteDataStore), defaultDataStore];
        let _: () = msg_send![
            &store,
            removeDataOfTypes: &*types,
            modifiedSince: &*since,
            completionHandler: &*completion
        ];
    }
}
