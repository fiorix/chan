//! Open a page link in the device's registered application.

use tauri_plugin_opener::OpenerExt;

fn validated_url(target: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(target).map_err(|_| "invalid external URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https" | "mailto" | "tel") {
        return Err("external links must use http, https, mailto or tel".into());
    }
    Ok(url)
}

pub(crate) fn open<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    target: &str,
) -> Result<(), String> {
    let url = validated_url(target)?;
    app.opener()
        .open_url(url.as_str(), None::<&str>)
        .map_err(|error| format!("opening an external link: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_external_link_schemes_reach_the_native_opener() {
        for target in [
            "https://example.com/path?q=a%20b#section",
            "http://localhost:8080/",
            "mailto:someone@example.com",
            "tel:+441234567890",
        ] {
            assert!(validated_url(target).is_ok(), "{target}");
        }
        for target in [
            "file:///tmp/example",
            "javascript:alert(1)",
            "data:text/html,hello",
            "custom:handler",
            "/tmp/example",
            "--help",
            "https://",
        ] {
            assert!(validated_url(target).is_err(), "{target}");
        }
    }
}
