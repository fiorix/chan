//! Optional managed-page membership on layout writes and event attach.

use axum::http::StatusCode;
use axum::response::Response;

use crate::error::{err, err_code};
use crate::state::AppState;

/// `true` means a confirmed missing row or wrong library/tenant. A legacy or
/// unmanaged page supplies no marker and keeps its existing behavior. This
/// read is bounded: it does not serialize a later layout write with discard.
pub(super) fn discarded(
    state: &AppState,
    managed: Option<&str>,
    window_id: Option<&str>,
) -> Result<bool, Box<Response>> {
    let Some(library_id) = managed else {
        return Ok(false);
    };
    let library_id = library_id.trim();
    // Match the exact key the session route will write. The event route
    // already normalizes its id before calling this reader.
    let window_id = window_id.filter(|id| !id.trim().is_empty());
    let Some(window_id) = window_id.filter(|_| !library_id.is_empty()) else {
        return Err(Box::new(err(
            StatusCode::BAD_REQUEST,
            "managed window requires a library and window id".into(),
        )));
    };
    let unavailable = || {
        Box::new(err_code(
            StatusCode::SERVICE_UNAVAILABLE,
            "window membership unavailable; retry".into(),
            "managed_window_unavailable",
            serde_json::json!({}),
        ))
    };
    let chan_library::UnserveScope::Host(host) = &state.unserve else {
        return Err(unavailable());
    };
    let host = host.upgrade().ok_or_else(unavailable)?;
    host.managed_window_exists(library_id, &state.prefix, window_id)
        .map(|exists| !exists)
        .map_err(|error| {
            tracing::warn!(%error, "checking managed window membership");
            unavailable()
        })
}

pub(super) fn refusal() -> Response {
    err_code(
        StatusCode::GONE,
        "window was discarded".into(),
        "window_discarded",
        serde_json::json!({}),
    )
}

#[cfg(test)]
pub(super) mod test_support {
    use std::path::Path;
    use std::sync::Arc;

    use chan_library::{
        Error, HostControl, MissingPath, OpenOutsideAck, WorkspaceLifecycleOutcome,
    };

    use chan_library::windows::WindowRecord;

    use crate::state::AppState;

    type Check = dyn Fn(&str, &str, &str) -> Result<bool, Error> + Send + Sync;
    struct MembershipHost(Box<Check>);

    pub fn install(
        state: &mut Arc<AppState>,
        check: impl Fn(&str, &str, &str) -> Result<bool, Error> + Send + Sync + 'static,
    ) -> Arc<dyn HostControl> {
        let host: Arc<dyn HostControl> = Arc::new(MembershipHost(Box::new(check)));
        Arc::get_mut(state).unwrap().unserve =
            chan_library::UnserveScope::Host(Arc::downgrade(&host));
        host
    }

    #[async_trait::async_trait]
    impl HostControl for MembershipHost {
        fn managed_window_exists(
            &self,
            library: &str,
            prefix: &str,
            window: &str,
        ) -> Result<bool, Error> {
            (self.0)(library, prefix, window)
        }
        async fn close_workspace_for_root(
            &self,
            _: &Path,
            _: bool,
        ) -> Result<WorkspaceLifecycleOutcome, Error> {
            unreachable!()
        }
        async fn remove_workspace_for_root(
            &self,
            _: &Path,
            _: bool,
            _: chan_workspace::UnsavedText,
        ) -> Result<WorkspaceLifecycleOutcome, Error> {
            unreachable!()
        }
        fn assemble_window_records(&self) -> Vec<WindowRecord> {
            unreachable!()
        }
        fn discard_window(&self, _: &str) -> Result<bool, Error> {
            unreachable!()
        }
        fn live_terminal_count(&self, _: &str) -> usize {
            unreachable!()
        }
        fn hosts_tunnels(&self) -> bool {
            unreachable!()
        }
        fn tunnel_registry(&self) -> Arc<chan_revtunnel::server::TunnelRegistry> {
            unreachable!()
        }
        async fn open_outside_workspace(
            &self,
            _: &Path,
            _: &str,
            _: MissingPath,
            _: bool,
        ) -> Result<OpenOutsideAck, Error> {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn assert_unavailable(response: Response) {
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
            "managed_window_unavailable"
        );
    }

    #[tokio::test]
    async fn managed_window_unavailable_and_malformed_are_not_discarded() {
        let mut state = crate::state::test_support::make_test_state(false);
        assert!(!discarded(&state, None, Some("browser")).unwrap());
        assert_unavailable(*discarded(&state, Some("local"), Some("w")).unwrap_err()).await;
        for (library, window) in [("", Some("w")), ("local", None), ("local", Some(" "))] {
            assert_eq!(
                discarded(&state, Some(library), window)
                    .unwrap_err()
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        let host = test_support::install(&mut state, |_, _, _| {
            Err(chan_library::Error::Config("unreadable registry".into()))
        });
        assert_unavailable(*discarded(&state, Some("local"), Some("w")).unwrap_err()).await;
        assert!(!discarded(&state, None, Some("legacy")).unwrap());
        drop(host);
        assert_unavailable(*discarded(&state, Some("local"), Some("w")).unwrap_err()).await;
    }
}
