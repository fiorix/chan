//! The page chan-desktop's sign-in ends on in the browser: a
//! server-rendered dead end that says the sign-in worked and that the
//! window can be closed.
//!
//! After consent, chan-desktop's loopback listener sends the browser to
//! `/profile?desktop_authorized=1`, a URL released desktops send and
//! cannot change; identity answers it with a 303 to [`PATH`], so the
//! marker leaves the address bar. Every other `/profile` request is the
//! account SPA, and a plain sign-in lands on the SPA at `/`.
//!
//! The page carries no script, link or form: a script cannot close a
//! window it did not open, so the page only says what happened. It
//! renders in the shared [`crate::pages`] shell under its security
//! headers (`no-store` among them), and only for a signed-in session,
//! since it claims a sign-in; anyone else is sent to `/` to sign in.

use axum::extract::State;
use axum::http::Uri;
use axum::response::{Html, IntoResponse, Redirect, Response};
use tower_sessions::Session;

use crate::http::{current_user_id_optional, AppState};
use crate::{pages, static_files, Result};

/// Where the desktop sign-in's browser ends.
pub(crate) const PATH: &str = "/signed-in";

/// The query parameter chan-desktop's loopback listener puts on its
/// `/profile` landing, and the one value it sends.
const DESKTOP_MARKER: &str = "desktop_authorized";
const DESKTOP_MARKER_VALUE: &str = "1";

const HEADING: &str = "You have successfully authenticated";
const LINE: &str = "You can now close this window.";

/// `GET /signed-in`: the dead end for a signed-in session, a 303 to
/// sign-in for anything else. The session check is the revocation-aware
/// one, so a signed-out or revoked cookie is anyone else.
pub(crate) async fn page(State(state): State<AppState>, session: Session) -> Result<Response> {
    if current_user_id_optional(&state, &session).await?.is_none() {
        return Ok(Redirect::to("/").into_response());
    }
    Ok((pages::security_headers(), Html(render())).into_response())
}

/// `GET /profile`: chan-desktop's post-consent landing goes to [`PATH`],
/// which applies its own session check, so the marker leaves the address
/// bar. Any other GET of `/profile` is the SPA.
pub(crate) async fn profile(uri: Uri) -> Response {
    if carries_desktop_marker(uri.query()) {
        return Redirect::to(PATH).into_response();
    }
    static_files::handler(uri).await
}

/// The marker's first occurrence decides, form-decoded, and only the exact
/// value `1` counts.
fn carries_desktop_marker(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == DESKTOP_MARKER)
        .is_some_and(|(_, value)| value == DESKTOP_MARKER_VALUE)
}

fn render() -> String {
    pages::render(&pages::Page {
        title: HEADING,
        head_extra: "",
        body: &format!(
            r#"<span class="mark" aria-hidden="true"></span>
    <h1>{HEADING}</h1>
    <p class="muted">{LINE}</p>"#
        ),
    })
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::{header, StatusCode};

    use super::*;

    #[test]
    fn the_desktop_marker_is_exactly_its_one_value() {
        for query in [
            "desktop_authorized=1",
            "desktop_authorized=1&d=abc",
            "d=abc&desktop_authorized=1",
            "desktop_authorized=%31",
            "desktop_authorized=1&desktop_authorized=2",
        ] {
            assert!(carries_desktop_marker(Some(query)), "{query}");
        }
        for query in [
            "",
            "d=abc",
            "desktop_authorized",
            "desktop_authorized=",
            "desktop_authorized=0",
            "desktop_authorized=2",
            "desktop_authorized=11",
            "desktop_authorized=true",
            "desktop_authorized=1%20",
            "desktop_authorized=2&desktop_authorized=1",
            "Desktop_authorized=1",
        ] {
            assert!(!carries_desktop_marker(Some(query)), "{query}");
        }
        assert!(!carries_desktop_marker(None));
    }

    #[test]
    fn the_page_says_the_two_sentences_and_offers_nothing() {
        let html = render();
        assert!(html.starts_with("<!doctype html>"), "{html}");
        assert!(
            html.contains("<title>You have successfully authenticated</title>"),
            "{html}"
        );
        assert!(
            html.contains("<h1>You have successfully authenticated</h1>"),
            "{html}"
        );
        assert!(
            html.contains("<p class=\"muted\">You can now close this window.</p>"),
            "{html}"
        );
        for absent in ["<script", "<a ", "<form", "<meta http-equiv"] {
            assert!(!html.contains(absent), "{absent} in {html}");
        }
    }

    #[tokio::test]
    async fn the_desktop_landing_goes_to_the_signed_in_page() {
        let response = profile("/profile?desktop_authorized=1".parse().unwrap()).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], PATH);
    }

    #[tokio::test]
    async fn any_other_profile_request_is_the_spa() {
        let spa = static_files::handler("/profile".parse().unwrap()).await;
        let spa_status = spa.status();
        let spa_headers = spa.headers().clone();
        let spa_body = to_bytes(spa.into_body(), 1 << 20).await.unwrap();
        assert_eq!(spa_status, StatusCode::OK);
        for uri in [
            "/profile",
            "/profile?desktop_authorized=2",
            "/profile?d=abc",
        ] {
            let response = profile(uri.parse().unwrap()).await;
            assert_eq!(response.status(), spa_status, "{uri}");
            assert_eq!(response.headers(), &spa_headers, "{uri}");
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            assert_eq!(body, spa_body, "{uri}");
        }
    }
}
