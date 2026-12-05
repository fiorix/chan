use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{routing::get, Router};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{protocol::CloseFrame, Message};

use super::*;

const BOUND: Duration = Duration::from_secs(5);

pub(super) type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) struct Server(tokio::task::JoinHandle<()>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) async fn serve(app: Router) -> (SocketAddr, Server) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = Server(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    }));
    (address, server)
}

pub(super) async fn dial(address: SocketAddr, path: &str) -> Client {
    tokio::time::timeout(
        BOUND,
        tokio_tungstenite::connect_async(format!("ws://{address}{path}")),
    )
    .await
    .expect("upgrade before deadline")
    .expect("WebSocket upgrade")
    .0
}

pub(super) fn close_frames() -> [Option<CloseFrame>; 3] {
    [
        Some(CloseFrame {
            code: 1000.into(),
            reason: "fixture-complete".into(),
        }),
        Some(CloseFrame {
            code: 4007.into(),
            reason: "custom close".into(),
        }),
        None,
    ]
}

pub(super) async fn assert_reply<S>(
    client: &mut tokio_tungstenite::WebSocketStream<S>,
    close: Option<CloseFrame>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(BOUND, async {
        client.send(Message::Close(close.clone())).await.unwrap();
        loop {
            let frame = client
                .next()
                .await
                .expect("Close reply before EOF")
                .expect("Close reply before transport error");
            if let Message::Close(reply) = frame {
                assert_eq!(reply, close, "echo the peer's code and reason exactly");
                break;
            }
        }
        assert!(client.next().await.is_none(), "EOF after the Close reply");
    })
    .await
    .expect("Close handshake completes before deadline");
}

async fn opening(client: &mut Client, kind: Option<&str>) {
    tokio::time::timeout(BOUND, async {
        loop {
            let frame = client.next().await.unwrap().unwrap();
            if let Message::Text(text) = frame {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                if kind.is_none_or(|kind| value["type"] == kind) {
                    break;
                }
            } else {
                assert!(!matches!(frame, Message::Close(_)), "closed before attach");
            }
        }
    })
    .await
    .expect("opening frame before deadline");
}

#[tokio::test]
async fn terminal_client_close_is_echoed() {
    let state = crate::state::test_support::make_test_state(false);
    let session = state
        .terminal_sessions
        .create_tmux_pane_for_test(1, 1, portable_pty::PtySize::default())
        .unwrap();
    let (address, _server) = serve(
        Router::new()
            .route("/api/terminal/ws", get(api_terminal_ws))
            .with_state(state.clone()),
    )
    .await;
    for close in close_frames() {
        let mut client = dial(
            address,
            &format!("/api/terminal/ws?session={}", session.id()),
        )
        .await;
        opening(&mut client, Some("ready")).await;
        assert_reply(&mut client, close).await;
        assert!(state.terminal_sessions.attach(session.id(), None).is_some());
    }
}

#[tokio::test]
async fn event_watch_client_close_is_echoed() {
    let state = crate::state::test_support::make_test_state(false);
    let (address, _server) = serve(
        Router::new()
            .route("/ws", get(ws_upgrade))
            .with_state(state),
    )
    .await;
    for close in close_frames() {
        let mut client = dial(address, "/ws?h=close-test&w=close-window").await;
        opening(&mut client, Some("session_client")).await;
        assert_reply(&mut client, close).await;
    }
}

#[tokio::test]
async fn doc_client_close_is_echoed() {
    let (_cfg, _root, state) = tests::served_state();
    state
        .try_workspace()
        .unwrap()
        .write_text("a.md", "note\n")
        .unwrap();
    let (address, _server) = serve(
        Router::new()
            .route("/api/doc/ws", get(api_doc_ws))
            .with_state(state),
    )
    .await;
    for close in close_frames() {
        let mut client = dial(address, "/api/doc/ws?path=a.md&w=close-window").await;
        opening(&mut client, Some("snapshot")).await;
        assert_reply(&mut client, close).await;
    }
}

#[tokio::test]
async fn scene_client_close_is_echoed() {
    let (_cfg, _root, state) = tests::served_state();
    state.try_workspace().unwrap().write_text(
        "b.excalidraw",
        r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
    ).unwrap();
    let (address, _server) = serve(
        Router::new()
            .route("/api/scene/ws", get(api_scene_ws))
            .with_state(state),
    )
    .await;
    for close in close_frames() {
        let mut client = dial(address, "/api/scene/ws?path=b.excalidraw&w=close-window").await;
        opening(&mut client, Some("snapshot")).await;
        assert_reply(&mut client, close).await;
    }
}

fn library_host() -> (tempfile::TempDir, Arc<crate::WorkspaceHost>) {
    let home = tempfile::tempdir().unwrap();
    let library = chan_workspace::Library::open_at(home.path().join("config.toml")).unwrap();
    let host = Arc::new(crate::WorkspaceHost::new(library, crate::route_builder()));
    (home, host)
}

async fn library_close(path: &str) {
    let (_home, host) = library_host();
    let (address, _server) = serve(launcher_router(host, None, None)).await;
    for close in close_frames() {
        let mut client = dial(address, path).await;
        opening(&mut client, None).await;
        assert_reply(&mut client, close).await;
    }
}

#[tokio::test]
async fn library_windows_client_close_is_echoed() {
    library_close("/api/library/windows/watch").await;
}

#[tokio::test]
async fn library_color_client_close_is_echoed() {
    library_close("/api/library/local-color/watch").await;
}

#[tokio::test]
async fn library_theme_client_close_is_echoed() {
    library_close("/api/library/local-theme/watch").await;
}

#[tokio::test]
async fn tunnel_control_client_close_is_echoed() {
    let (_home, host) = library_host();
    let (address, _server) = serve(launcher_router(host.clone(), None, None)).await;
    let spec = chan_revtunnel::parse_spec("0:12345", chan_revtunnel::Proto::Tcp).unwrap();
    for (number, close) in close_frames().into_iter().enumerate() {
        let id = format!("close-test-{number}");
        let mut registration = host.tunnel_registry().register(&id, &spec);
        let mut client = dial(
            address,
            &format!("{}?tunnel={id}", chan_revtunnel::wire::CONTROL_PATH),
        )
        .await;
        assert_reply(&mut client, close).await;
        // The socket never answered, so its close frees the tunnel for the
        // next app's dial rather than ending it.
        tokio::time::timeout(BOUND, async {
            while host.tunnel_registry().attach_control(&id).is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the closed control socket never freed its tunnel");
        assert!(registration.desktop_gone.try_recv().is_err());
    }
}
