//! Confirm dialogs that honor Return-to-default on macOS and GTK.
//!
//! A confirm routed through `tauri_plugin_dialog` (rfd under the hood)
//! gets the button ORDER right, but on macOS rfd's async alert
//! window never becomes *key*, so a Return keypress is never routed to the
//! default button -- the user must click. There is no plugin-level setter to
//! fix it (traced to tauri-plugin-dialog 2.7.1 -> rfd 0.16.0).
//!
//! On macOS we therefore build an `NSAlert` directly, give its default
//! (first/blue) button the Return key-equivalent, give the secondary button
//! Escape, bring the app forward, and run it MODALLY. `runModal` makes the
//! alert's window key and main and spins its own nested event loop, so Return
//! reaches the default button and -- unlike rfd's *blocking* show, which would
//! wedge the outer event loop -- it cannot deadlock the main thread (it pumps
//! itself).
//!
//! On GTK, rfd's async message dialog spawns its own GTK loop thread, makes
//! message labels selectable (taking initial focus), sets no default response,
//! and leaves `GtkMessageDialog`'s ATK accessible name as the generic level
//! string `"Information"`. `close_window` therefore builds a `gtk::MessageDialog`
//! directly on Tauri's main thread, sets its window title and ATK accessible
//! name, sets `Keep Window` as the focused Return default, and handles both
//! responses and widget destruction without blocking the outer loop.
//!
//! On Win32 (and for `confirm` on GTK) the plugin dialog handles the prompt
//! and its result is dispatched back to the main thread. Callers stay
//! platform-agnostic.
//!
//! `confirm` is callback-shaped: the result callback runs on the main thread.
//! On macOS the modal is scheduled via `run_on_main_thread`, so it fires on a
//! fresh main-loop turn (after the calling window-close handler unwinds), which
//! keeps the close path non-blocking and leaves the bury / destroy / hide side
//! effects on the main thread.

use tauri::AppHandle;

#[cfg(target_os = "macos")]
use objc2::MainThreadMarker;

const CLOSE_WINDOW_TITLE: &str = "Close this window and quit chan?";
const CLOSE_WINDOW_KEEP: &str = "Keep Window";
const CLOSE_WINDOW_QUIT: &str = "Close and Quit";
const CLOSE_WINDOW_CANCEL: &str = "Cancel";

/// Show a two-button confirm. `on_result(true)` runs when the user chose the
/// default (first/blue) button; `on_result(false)` for the secondary button
/// or Escape. The callback runs on the main thread.
pub(crate) fn confirm(
    app: &AppHandle,
    title: &str,
    message: &str,
    default_label: &str,
    secondary_label: &str,
    on_result: impl FnOnce(bool) + Send + 'static,
) {
    #[cfg(target_os = "macos")]
    {
        let title = title.to_owned();
        let message = message.to_owned();
        let default_label = default_label.to_owned();
        let secondary_label = secondary_label.to_owned();
        let scheduled = app.run_on_main_thread(move || {
            let mtm = MainThreadMarker::new()
                .expect("run_on_main_thread closure must execute on the main thread");
            let chose_default = run_native_alert(
                mtm,
                &title,
                &message,
                &default_label,
                Some(&secondary_label),
            );
            on_result(chose_default);
        });
        if let Err(e) = scheduled {
            // Scheduling failed: the callback never runs, so `on_result` is
            // never called with either choice and this warning is the only
            // record of the failure.
            tracing::warn!(error = %e, "scheduling native confirm dialog failed");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
        app.dialog()
            .message(message)
            .title(title)
            .buttons(MessageDialogButtons::OkCancelCustom(
                default_label.to_owned(),
                secondary_label.to_owned(),
            ))
            .show({
                let app = app.clone();
                move |answer| dispatch_result(&app, answer, on_result)
            });
    }
}

/// Last-window question for a surface with no SPA. Keep is the Return
/// default; Escape and dismiss also keep. The separate Cancel button gives
/// both platform dialog APIs an explicit safe Escape result.
pub(crate) fn close_window(
    app: &AppHandle,
    message: &str,
    on_result: impl FnOnce(bool) + Send + 'static,
) {
    #[cfg(target_os = "macos")]
    {
        let message = message.to_owned();
        let scheduled = app.run_on_main_thread(move || {
            use objc2_app_kit::{NSAlert, NSAlertSecondButtonReturn, NSApplication};
            use objc2_foundation::NSString;
            let mtm = MainThreadMarker::new().expect("native close runs on the main thread");
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(CLOSE_WINDOW_TITLE));
            alert.setInformativeText(&NSString::from_str(&message));
            alert
                .addButtonWithTitle(&NSString::from_str(CLOSE_WINDOW_KEEP))
                .setKeyEquivalent(&NSString::from_str("\r"));
            alert
                .addButtonWithTitle(&NSString::from_str(CLOSE_WINDOW_QUIT))
                .setKeyEquivalent(&NSString::from_str(""));
            alert
                .addButtonWithTitle(&NSString::from_str(CLOSE_WINDOW_CANCEL))
                .setKeyEquivalent(&NSString::from_str("\u{1b}"));
            #[allow(deprecated)]
            NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
            on_result(alert.runModal() == NSAlertSecondButtonReturn);
        });
        if let Err(error) = scheduled {
            tracing::warn!(%error, "scheduling native close question failed");
        }
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gtk::prelude::*;

        let app_result = app.clone();
        let message = message.to_owned();
        let scheduled = app.run_on_main_thread(move || {
            let dialog = gtk::MessageDialog::new(
                None::<&gtk::Window>,
                gtk::DialogFlags::MODAL,
                gtk::MessageType::Info,
                gtk::ButtonsType::None,
                CLOSE_WINDOW_TITLE,
            );
            dialog.set_title(CLOSE_WINDOW_TITLE);
            dialog.set_secondary_text(Some(&message));
            if let Some(accessible) = dialog.accessible() {
                // GtkMessageDialog initializes its ATK accessible name to the
                // stock level string ("Information"), which shadows the window
                // title on AT-SPI unless overwritten here.
                accessible.set_name(CLOSE_WINDOW_TITLE);
            }
            let keep = dialog.add_button(CLOSE_WINDOW_KEEP, gtk::ResponseType::Yes);
            dialog.add_button(CLOSE_WINDOW_QUIT, gtk::ResponseType::No);
            dialog.add_button(CLOSE_WINDOW_CANCEL, gtk::ResponseType::Cancel);
            dialog.set_default_response(gtk::ResponseType::Yes);
            dialog.set_position(gtk::WindowPosition::Center);

            let callback = Rc::new(RefCell::new(Some(on_result)));

            let app_for_response = app_result.clone();
            let cb_for_response = Rc::clone(&callback);
            dialog.connect_response(move |dialog, response| {
                if let Some((outcome, cb)) = take_gtk_close_response(&cb_for_response, response) {
                    if outcome.destroy_dialog {
                        // SAFETY: GTK's documented async dialog pattern; signal
                        // emission holds a ref to `dialog`, `callback` has
                        // already been drained with its `RefMut` dropped so
                        // `connect_destroy` is a no-op, and `dialog` is not
                        // accessed again after destruction.
                        unsafe {
                            dialog.destroy();
                        }
                    }
                    dispatch_result(&app_for_response, outcome.close, cb);
                }
            });

            let app_for_destroy = app_result;
            let cb_for_destroy = callback;
            dialog.connect_destroy(move |_| {
                if let Some(cb) = take_gtk_close_destroy(&cb_for_destroy) {
                    dispatch_result(&app_for_destroy, false, cb);
                }
            });

            dialog.show_all();
            keep.grab_focus();
            dialog.present();
        });
        if let Err(error) = scheduled {
            tracing::warn!(%error, "scheduling native close question failed");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "freebsd")))]
    {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogResult};
        app.dialog()
            .message(message)
            .title(CLOSE_WINDOW_TITLE)
            .buttons(MessageDialogButtons::YesNoCancelCustom(
                CLOSE_WINDOW_KEEP.into(),
                CLOSE_WINDOW_QUIT.into(),
                CLOSE_WINDOW_CANCEL.into(),
            ))
            .show_with_result({
                let app = app.clone();
                move |answer| {
                    dispatch_result(
                        &app,
                        matches!(
                            answer,
                            MessageDialogResult::Custom(ref label) if label == CLOSE_WINDOW_QUIT
                        ),
                        on_result,
                    );
                }
            });
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GtkCloseOutcome {
    close: bool,
    destroy_dialog: bool,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn take_gtk_close_response<F>(
    pending: &std::cell::RefCell<Option<F>>,
    response: gtk::ResponseType,
) -> Option<(GtkCloseOutcome, F)> {
    let cb = pending.borrow_mut().take()?;
    Some((
        GtkCloseOutcome {
            close: response == gtk::ResponseType::No,
            destroy_dialog: response != gtk::ResponseType::DeleteEvent,
        },
        cb,
    ))
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn take_gtk_close_destroy<F>(pending: &std::cell::RefCell<Option<F>>) -> Option<F> {
    pending.borrow_mut().take()
}

/// Plugin dialogs complete on a worker thread and GTK dialog handlers run
/// inside GTK signal emission; dispatch the result onto a fresh main-loop turn
/// so callers safely read or mutate native webviews after dialog teardown.
#[cfg(not(target_os = "macos"))]
fn dispatch_result(app: &AppHandle, answer: bool, on_result: impl FnOnce(bool) + Send + 'static) {
    if let Err(error) = app.run_on_main_thread(move || on_result(answer)) {
        tracing::warn!(%error, "scheduling native dialog result failed");
    }
}

/// Build and run a native `NSAlert` modally on the main thread. Returns true
/// when the user chose the default (first) button. `secondary_label` is
/// `None` for a single-OK notice.
///
/// Must be called on the main thread (`NSAlert` is main-thread-only); the
/// `MainThreadMarker` proves it.
#[cfg(target_os = "macos")]
fn run_native_alert(
    mtm: MainThreadMarker,
    title: &str,
    message: &str,
    default_label: &str,
    secondary_label: Option<&str>,
) -> bool {
    use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication};
    use objc2_foundation::NSString;

    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    alert.setAlertStyle(NSAlertStyle::Informational);

    // First button added is the default: rightmost, blue. AppKit already keys
    // it to Return, but we set it explicitly so the routing never depends on
    // that implicit default. `runModal` below makes the alert window key so Return
    // actually reaches this button.
    let default_btn = alert.addButtonWithTitle(&NSString::from_str(default_label));
    default_btn.setKeyEquivalent(&NSString::from_str("\r"));
    if let Some(secondary) = secondary_label {
        let secondary_btn = alert.addButtonWithTitle(&NSString::from_str(secondary));
        // Escape dismisses to the secondary (the safe "Keep open" / "Cancel" /
        // "Later" choice), preserving the previous Escape behaviour.
        secondary_btn.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    }

    // The prompt can fire while chan is not frontmost (notably the on-launch
    // update-ready prompt). Bring the app forward so the modal alert becomes
    // key and Return routes. `activateIgnoringOtherApps` is deprecated on
    // macOS 14 but is the only variant available below it; `#[allow(deprecated)]`
    // mirrors the deprecated-but-still-correct AppKit calls in `dropped_paths.rs`.
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);

    // Synchronous, self-pumping nested modal loop -- safe on the main thread
    // (it does not depend on the outer event loop, so no deadlock).
    let response = alert.runModal();
    response == NSAlertFirstButtonReturn
}

#[cfg(test)]
mod tests {
    #[test]
    fn plugin_dialog_answers_return_to_the_main_thread() {
        let production = include_str!("native_dialog.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let confirm = production
            .split("pub(crate) fn confirm(")
            .nth(1)
            .unwrap()
            .split("pub(crate) fn close_window(")
            .next()
            .unwrap();
        let close_plugin_arm = production
            .split("pub(crate) fn close_window(")
            .nth(1)
            .unwrap()
            .split("#[cfg(not(any(target_os = \"macos\", target_os = \"linux\", target_os = \"freebsd\")))]")
            .nth(1)
            .unwrap()
            .split("fn dispatch_result(")
            .next()
            .unwrap();
        assert!(confirm.contains("dispatch_result(&app, answer, on_result)"));
        assert!(close_plugin_arm.contains("dispatch_result("));
        assert!(production.contains("app.run_on_main_thread(move || on_result(answer))"));
    }

    #[test]
    fn gtk_close_window_sets_safe_default_focus_and_accessible_name() {
        let production = include_str!("native_dialog.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let gtk_arm = production
            .split("pub(crate) fn close_window(")
            .nth(1)
            .unwrap()
            .split("#[cfg(any(target_os = \"linux\", target_os = \"freebsd\"))]")
            .nth(1)
            .unwrap()
            .split("#[cfg(not(any(target_os = \"macos\", target_os = \"linux\", target_os = \"freebsd\")))]")
            .next()
            .unwrap();
        let set_title = gtk_arm
            .find("dialog.set_title(CLOSE_WINDOW_TITLE)")
            .unwrap();
        let set_name = gtk_arm
            .find("accessible.set_name(CLOSE_WINDOW_TITLE)")
            .unwrap();
        assert!(
            set_title < set_name,
            "window title must be set before overriding ATK accessible name"
        );
        let show_all = gtk_arm.find("dialog.show_all()").unwrap();
        let grab_focus = gtk_arm.find("keep.grab_focus()").unwrap();
        assert!(
            show_all < grab_focus,
            "Keep Window must grab focus after show_all"
        );
        assert!(gtk_arm.contains("dialog.set_default_response(gtk::ResponseType::Yes)"));
        assert!(gtk_arm.contains("dialog.connect_destroy("));
        assert!(
            !gtk_arm.contains("dialog.close()"),
            "GTK close_window must destroy synchronously instead of queueing gtk_window_close"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn gtk_close_window_response_matrix_and_once_semantics() {
        use std::cell::RefCell;

        use super::{take_gtk_close_destroy, take_gtk_close_response, GtkCloseOutcome};

        let pending = RefCell::new(Some("quit"));
        assert_eq!(
            take_gtk_close_response(&pending, gtk::ResponseType::No),
            Some((
                GtkCloseOutcome {
                    close: true,
                    destroy_dialog: true,
                },
                "quit"
            ))
        );
        assert_eq!(
            take_gtk_close_response(&pending, gtk::ResponseType::No),
            None,
            "duplicate response must be ignored"
        );
        assert_eq!(
            take_gtk_close_destroy(&pending),
            None,
            "destroy after handled response must be a no-op"
        );

        for safe in [
            gtk::ResponseType::Yes,
            gtk::ResponseType::Cancel,
            gtk::ResponseType::None,
            gtk::ResponseType::Ok,
            gtk::ResponseType::Close,
            gtk::ResponseType::Other(0),
        ] {
            let pending = RefCell::new(Some("keep"));
            assert_eq!(
                take_gtk_close_response(&pending, safe),
                Some((
                    GtkCloseOutcome {
                        close: false,
                        destroy_dialog: true,
                    },
                    "keep"
                )),
                "{safe:?} must keep the window and destroy the dialog"
            );
            assert_eq!(take_gtk_close_destroy(&pending), None);
        }

        let delete_pending = RefCell::new(Some("delete"));
        assert_eq!(
            take_gtk_close_response(&delete_pending, gtk::ResponseType::DeleteEvent),
            Some((
                GtkCloseOutcome {
                    close: false,
                    destroy_dialog: false,
                },
                "delete"
            ))
        );
        assert_eq!(take_gtk_close_destroy(&delete_pending), None);

        let destroy_pending = RefCell::new(Some("direct-destroy"));
        assert_eq!(
            take_gtk_close_destroy(&destroy_pending),
            Some("direct-destroy")
        );
        assert_eq!(
            take_gtk_close_response(&destroy_pending, gtk::ResponseType::No),
            None
        );
        assert_eq!(take_gtk_close_destroy(&destroy_pending), None);
    }
}
